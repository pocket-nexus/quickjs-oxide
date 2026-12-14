//! Class-name numbering, optional PocketJS vocabulary checking, and `styles.json`
//! emission (`docs/perceus-ui/design.md` `D11`, `docs/perceus-ui/implementation.md#29-styles`).
//!
//! This layer does **not** interpret the meaning of any class name, evaluate themes,
//! emit `DCST` binary tables, bake assets, or write `.pkb` bundles — all of those
//! belong to PocketJS's own tools. Here we:
//!
//! 1. Canonicalize class-name literals (`"a b"` and `"b a"` map to the same entry).
//! 2. Reject unsupported variant prefixes (`PUI501`; only `focus:` and `active:` are valid).
//! 3. Optionally check membership against a PocketJS-published vocabulary data file (`PUI503`),
//!    without implementing the meaning of any class name.
//! 4. Enumerate conditional `class` combinations up to `256` (`PUI502` finding past 256).
//! 5. Assign sequential integer IDs (`0..N`, `-1` for empty) and emit `styles.json` with
//!    source locations so PocketJS's tool can report unknown class names at their exact source site.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::engine::compiler::ui::diag::push_json_escaped;

/// Sentinel style ID meaning "no style applied".
pub const STYLE_ID_NONE: i32 = -1;

/// Maximum Cartesian combinations for a conditional `class={...}` expression (`PUI502`).
pub const MAX_CONDITIONAL_COMBINATIONS: usize = 256;

/// Source span of a class-name literal recorded in `styles.json` for PocketJS error reporting.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StyleLocation {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

/// Optional class-name vocabulary data file published by PocketJS (`D11`).
///
/// `qjsc` checks membership only and never implements the CSS/layout semantics of any name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyleVocabulary {
    /// Exact valid base utility class names (e.g. `"flex"`, `"p-4"`, `"bg-slate-900"`).
    pub classes: BTreeSet<String>,
    /// Allowed arbitrary-value utility prefixes (e.g. `"w-"`, `"h-"`, `"bg-"`, `"text-"`),
    /// matching tokens of the form `<prefix>[<arbitrary>]` (such as `w-[120px]`, `bg-[#112233]`).
    pub arbitrary_prefixes: BTreeSet<String>,
}

impl StyleVocabulary {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse a PocketJS class-name vocabulary file from JSON or newline-delimited text.
    ///
    /// Accepted formats:
    /// - JSON array of strings: `["flex", "p-4", ...]`
    /// - JSON object with `"classes"` / `"utilities"` / `"allowed"` array and optional
    ///   `"arbitraryPrefixes"` array:
    ///   `{"classes": ["flex", "p-4"], "arbitraryPrefixes": ["w-", "bg-"]}`
    /// - Plain newline-separated list of class names (`#` comments ignored).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::new());
        }
        if trimmed.starts_with('[') {
            let items = parse_json_string_array(trimmed)?;
            let mut vocab = Self::new();
            for item in items {
                vocab.insert_entry(item);
            }
            return Ok(vocab);
        }
        if trimmed.starts_with('{') {
            let mut vocab = Self::new();
            let mut found_any = false;
            for key in ["classes", "utilities", "allowed"] {
                if let Some(arr_slice) = extract_json_array_for_key(trimmed, key) {
                    found_any = true;
                    for item in parse_json_string_array(arr_slice)? {
                        vocab.insert_entry(item);
                    }
                }
            }
            if let Some(arr_slice) = extract_json_array_for_key(trimmed, "arbitraryPrefixes") {
                found_any = true;
                for pref in parse_json_string_array(arr_slice)? {
                    if !pref.is_empty() {
                        vocab.arbitrary_prefixes.insert(pref);
                    }
                }
            }
            if !found_any {
                return Err(
                    "style vocabulary JSON object must contain a `classes`, `utilities`, or `allowed` array"
                        .to_owned(),
                );
            }
            return Ok(vocab);
        }
        // Plain newline-separated vocabulary list
        let mut vocab = Self::new();
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            vocab.insert_entry(line.to_owned());
        }
        Ok(vocab)
    }

    fn insert_entry(&mut self, entry: String) {
        let t = entry.trim();
        if t.is_empty() {
            return;
        }
        if let Some(pref) = t.strip_suffix("[*]") {
            if !pref.is_empty() {
                self.arbitrary_prefixes.insert(pref.to_owned());
            }
        } else {
            self.classes.insert(t.to_owned());
        }
    }

    /// Check whether a base utility token (after stripping `focus:`/`active:` prefixes) is in
    /// the vocabulary.
    #[must_use]
    pub fn contains(&self, base_token: &str) -> bool {
        if self.classes.contains(base_token) {
            return true;
        }
        if let Some(bracket) = base_token.find('[')
            && base_token.ends_with(']')
            && bracket > 0
            && base_token.len() > bracket + 2
        {
            let prefix = &base_token[..bracket];
            if self.arbitrary_prefixes.contains(prefix) {
                return true;
            }
            // If no explicit arbitraryPrefixes list was published, allow well-formed
            // `<prefix>[...]` when any class in the vocabulary shares `<prefix>`.
            if self.arbitrary_prefixes.is_empty()
                && prefix.ends_with('-')
                && self.classes.iter().any(|c| c.starts_with(prefix))
            {
                return true;
            }
        }
        false
    }

    /// Return the closest known class name in the vocabulary (Levenshtein edit distance).
    #[must_use]
    pub fn suggest_closest(&self, token: &str) -> Option<String> {
        let max_dist = (token.len() / 2).clamp(1, 3);
        let mut best: Option<(usize, &str)> = None;
        for cand in &self.classes {
            let d = levenshtein(token, cand);
            if d <= max_dist && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, cand.as_str()));
            }
        }
        best.map(|(_, s)| s.to_owned())
    }
}

/// Diagnostic code emitted during class-name numbering (`PUI501`–`PUI503`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StyleDiagnosticCode {
    /// `PUI501`: Unsupported variant prefix (e.g. `hover:`, `md:`, `dark:`).
    UnsupportedVariant,
    /// `PUI502`: Conditional class expression exceeds 256 combinations (finding).
    TooManyCombinations,
    /// `PUI503`: Class name not present in the supplied PocketJS vocabulary (error).
    UnknownUtility,
}

impl StyleDiagnosticCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedVariant => "PUI501",
            Self::TooManyCombinations => "PUI502",
            Self::UnknownUtility => "PUI503",
        }
    }
}

/// Machine-applicable text replacement edit inside a class literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleTextEdit {
    pub range: Range<usize>,
    pub replacement: String,
}

/// Structured style-numbering diagnostic (`PUI501`–`PUI503`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleDiagnostic {
    pub code: StyleDiagnosticCode,
    pub span: Range<usize>,
    pub token: String,
    pub message: String,
    pub suggestion: Option<String>,
    pub edit: Option<StyleTextEdit>,
}

/// Segment of a conditional `class={...}` expression (`cx(...)`, ternary, or `cond && "..."`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassSegment {
    /// Always-present static class string.
    Static(String),
    /// Conditionally included class string (`cond && "cls"` -> `""` or `"cls"`).
    Optional(String),
    /// Mutually exclusive branch literals (`cond ? "a" : "b"`).
    Branches(Vec<String>),
}

/// One enumerated combination produced by Cartesian expansion of `ClassSegment`s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumeratedClassCombination {
    pub branch_indices: Vec<usize>,
    pub combined_literal: String,
    pub style_id: i32,
}

/// Pre-parsed PocketJS transition parameters for a canonical class literal (`contracts/spec/spec.ts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StyleTransitionSpec {
    /// Bitmask over `ANIMATABLE` indices `0..=38` (`prop_anim_bit`).
    pub mask: u64,
    /// Duration in milliseconds (`duration-0` -> `0`, default `150`).
    pub dur_ms: u16,
    /// PocketJS `Easing` ordinal (`0` Linear, `1` EaseIn, `2` EaseOut, `3` EaseInOut, `4` OutBack, `5` Spring, `6` SpringBouncy).
    pub easing: u8,
    /// Delay in milliseconds (default `0`).
    pub delay_ms: u16,
}

/// PocketJS `ANIMATABLE` bit index (`0..=38`) for `prop_id`, matching `contracts/spec/spec.ts::ANIMATABLE` 1:1.
#[must_use]
pub const fn prop_anim_bit(prop_id: i32) -> Option<u8> {
    Some(match prop_id {
        1 => 0,    // width
        2 => 1,    // height
        8 => 2,    // paddingT
        9 => 3,    // paddingR
        10 => 4,   // paddingB
        11 => 5,   // paddingL
        12 => 6,   // marginT
        13 => 7,   // marginR
        14 => 8,   // marginB
        15 => 9,   // marginL
        16 => 10,  // gap
        22 => 11,  // basis
        25 => 12,  // insetT
        26 => 13,  // insetR
        27 => 14,  // insetB
        28 => 15,  // insetL
        64 => 16,  // bgColor
        65 => 17,  // gradFrom
        66 => 18,  // gradTo
        68 => 19,  // radius
        69 => 20,  // opacity
        70 => 21,  // borderColor
        71 => 22,  // borderWidth
        96 => 23,  // textColor
        99 => 24,  // lineHeight
        100 => 25, // tracking
        128 => 26, // translateX
        129 => 27, // translateY
        130 => 28, // scale
        131 => 29, // rotate
        132 => 30, // scaleX
        133 => 31, // scaleY
        136 => 32, // rotateX
        137 => 33, // rotateY
        138 => 34, // translateZ
        140 => 35, // arcStart
        141 => 36, // arcSweep
        142 => 37, // arcWidth
        143 => 38, // skewX
        _ => return None,
    })
}

const ANIM_COLOR_MASK: u64 = (1 << 16) | (1 << 17) | (1 << 18) | (1 << 21) | (1 << 23);
const ANIM_OPACITY_MASK: u64 = 1 << 20;
const ANIM_TRANSFORM_MASK: u64 = (1 << 26)
    | (1 << 27)
    | (1 << 28)
    | (1 << 29)
    | (1 << 30)
    | (1 << 31)
    | (1 << 32)
    | (1 << 33)
    | (1 << 34)
    | (1 << 38);
const ANIM_DEFAULT_MASK: u64 = ANIM_COLOR_MASK | ANIM_OPACITY_MASK | ANIM_TRANSFORM_MASK;
const ANIM_ALL_MASK: u64 = (1u64 << 39) - 1;

/// Parse base-variant Tailwind motion tokens (`transition*`, `duration-*`, `delay-*`, `ease-*`)
/// from a class string, matching PocketJS `tailwind.ts::parseMotion` 1:1.
#[must_use]
pub fn parse_class_transition(literal: &str) -> Option<StyleTransitionSpec> {
    let mut saw_motion = false;
    let mut mask_opt: Option<u64> = None;
    let mut dur_opt: Option<u16> = None;
    let mut delay_opt: Option<u16> = None;
    let mut easing_opt: Option<u8> = None;

    for tok in literal.split_ascii_whitespace() {
        let (prefixes, base) = split_variant_prefixes(tok);
        if !prefixes.is_empty() {
            continue;
        }
        match base {
            "transition" => {
                saw_motion = true;
                mask_opt = Some(ANIM_DEFAULT_MASK);
                continue;
            }
            "transition-all" => {
                saw_motion = true;
                mask_opt = Some(ANIM_ALL_MASK);
                continue;
            }
            "transition-colors" => {
                saw_motion = true;
                mask_opt = Some(ANIM_COLOR_MASK);
                continue;
            }
            "transition-opacity" => {
                saw_motion = true;
                mask_opt = Some(ANIM_OPACITY_MASK);
                continue;
            }
            "transition-transform" => {
                saw_motion = true;
                mask_opt = Some(ANIM_TRANSFORM_MASK);
                continue;
            }
            _ => {}
        }
        let Some(dash) = base.find('-') else {
            continue;
        };
        if dash == 0 {
            continue;
        }
        let head = &base[..dash];
        let rest = &base[dash + 1..];
        if head == "duration" || head == "delay" {
            if !rest.is_empty()
                && rest.bytes().all(|b| b.is_ascii_digit())
                && let Ok(v) = rest.parse::<u16>()
            {
                saw_motion = true;
                if head == "duration" {
                    dur_opt = Some(v);
                } else {
                    delay_opt = Some(v);
                }
            }
        } else if head == "ease" {
            let e = match rest {
                "linear" => Some(0),
                "in" => Some(1),
                "out" => Some(2),
                "in-out" => Some(3),
                "out-back" => Some(4),
                "spring" => Some(5),
                "spring-bouncy" => Some(6),
                _ => None,
            };
            if let Some(code) = e {
                saw_motion = true;
                easing_opt = Some(code);
            }
        }
    }

    saw_motion.then(|| StyleTransitionSpec {
        mask: mask_opt.unwrap_or(ANIM_ALL_MASK),
        dur_ms: dur_opt.unwrap_or(150),
        easing: easing_opt.unwrap_or(3),
        delay_ms: delay_opt.unwrap_or(0),
    })
}

/// One numbered canonical class-name entry written to `styles.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberedStyleEntry {
    pub id: u16,
    pub classes: String,
    pub tokens: Vec<String>,
    pub locations: Vec<StyleLocation>,
    pub transition: Option<StyleTransitionSpec>,
}

/// Finalized output of [`StyleNumberer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberedStyles {
    pub entries: Vec<NumberedStyleEntry>,
    pub ids: BTreeMap<String, u16>,
    pub styles_json: String,
}

/// Summary parsed from `styles.json` for `qjsc ui inspect`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StylesJsonSummary {
    pub version: u32,
    pub entry_count: u32,
    pub image_count: u32,
    pub bytes: usize,
}

/// Canonicalize a class-name literal by splitting on ASCII whitespace, sorting tokens
/// lexicographically, and deduplicating identical tokens (`Implementation §2.9`).
#[must_use]
pub fn canonicalize_class_tokens(literal: &str) -> String {
    let mut tokens: Vec<&str> = literal.split_ascii_whitespace().collect();
    tokens.sort_unstable();
    tokens.dedup();
    tokens.join(" ")
}

/// Scan `(token, byte_range)` pairs in a class-name string literal.
#[must_use]
pub fn scan_class_tokens(literal: &str) -> Vec<(&str, Range<usize>)> {
    let mut out = Vec::new();
    let bytes = literal.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if start < i {
            out.push((&literal[start..i], start..i));
        }
    }
    out
}

/// Split variant prefix(es) from a utility token.
///
/// Only `focus:` and `active:` are valid on PocketJS (`PUI501`). Colons inside bracketed
/// arbitrary values (`bg-[rgb(1,2,3)]`, `[mask:...]`) are not treated as variant separators.
fn split_variant_prefixes(token: &str) -> (Vec<&str>, &str) {
    let mut prefixes = Vec::new();
    let mut rest = token;
    loop {
        let bracket_pos = rest.find('[').unwrap_or(rest.len());
        let Some(colon_pos) = rest[..bracket_pos].find(':') else {
            break;
        };
        prefixes.push(&rest[..colon_pos]);
        rest = &rest[colon_pos + 1..];
    }
    (prefixes, rest)
}

/// Assigns sequential integer style IDs (`0..N`) to canonical class-name entries and records
/// source locations for `styles.json` (`D11`).
#[derive(Clone, Debug, Default)]
pub struct StyleNumberer {
    vocabulary: Option<StyleVocabulary>,
    entries: Vec<NumberedStyleEntry>,
    canonical_to_id: BTreeMap<String, u16>,
}

impl StyleNumberer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_vocabulary(vocabulary: Option<StyleVocabulary>) -> Self {
        Self {
            vocabulary,
            entries: Vec::new(),
            canonical_to_id: BTreeMap::new(),
        }
    }

    /// Validate variant prefixes (`PUI501`) and optional vocabulary membership (`PUI503`),
    /// canonicalize `literal`, assign/reuse its integer ID, and record `location`.
    pub fn number_class_literal(
        &mut self,
        literal: &str,
        location: Option<StyleLocation>,
    ) -> Result<i32, Vec<StyleDiagnostic>> {
        let scanned = scan_class_tokens(literal);
        if scanned.is_empty() {
            return Ok(STYLE_ID_NONE);
        }

        let mut diags = Vec::new();
        for (tok, span) in &scanned {
            let (prefixes, base) = split_variant_prefixes(tok);
            for pref in &prefixes {
                if *pref != "focus" && *pref != "active" {
                    let suggested_prefix = match *pref {
                        "hover" | "focus-visible" | "focus-within" => Some("focus"),
                        "pressed" => Some("active"),
                        _ => None,
                    };
                    let (suggestion, edit) = if let Some(sp) = suggested_prefix {
                        let repl = format!("{sp}:{base}");
                        (
                            Some(repl.clone()),
                            Some(StyleTextEdit {
                                range: span.clone(),
                                replacement: repl,
                            }),
                        )
                    } else {
                        (None, None)
                    };
                    diags.push(StyleDiagnostic {
                        code: StyleDiagnosticCode::UnsupportedVariant,
                        span: span.clone(),
                        token: (*tok).to_owned(),
                        message: format!(
                            "Unsupported style variant `{pref}:` in `{tok}`; only `focus:` and `active:` are supported."
                        ),
                        suggestion,
                        edit,
                    });
                }
            }
            if base.is_empty() {
                diags.push(StyleDiagnostic {
                    code: StyleDiagnosticCode::UnknownUtility,
                    span: span.clone(),
                    token: (*tok).to_owned(),
                    message: format!("Empty utility class name in `{tok}`."),
                    suggestion: None,
                    edit: None,
                });
                continue;
            }
            if let Some(ref vocab) = self.vocabulary
                && !vocab.contains(base)
            {
                let sug_base = vocab.suggest_closest(base);
                let (suggestion, edit) = if let Some(sb) = sug_base {
                    let full = if prefixes.is_empty() {
                        sb
                    } else {
                        format!("{}:{sb}", prefixes.join(":"))
                    };
                    (
                        Some(full.clone()),
                        Some(StyleTextEdit {
                            range: span.clone(),
                            replacement: full,
                        }),
                    )
                } else {
                    (None, None)
                };
                diags.push(StyleDiagnostic {
                    code: StyleDiagnosticCode::UnknownUtility,
                    span: span.clone(),
                    token: (*tok).to_owned(),
                    message: format!(
                        "Unknown class name `{tok}` (not present in PocketJS style vocabulary)."
                    ),
                    suggestion,
                    edit,
                });
            }
        }

        if !diags.is_empty() {
            return Err(diags);
        }

        let canonical = canonicalize_class_tokens(literal);
        if canonical.is_empty() {
            return Ok(STYLE_ID_NONE);
        }

        if let Some(&existing_id) = self.canonical_to_id.get(&canonical) {
            if let Some(loc) = location {
                let entry = &mut self.entries[usize::from(existing_id)];
                if !entry.locations.contains(&loc) {
                    entry.locations.push(loc);
                }
            }
            return Ok(i32::from(existing_id));
        }

        let next_id = u16::try_from(self.entries.len()).map_err(|_| {
            vec![StyleDiagnostic {
                code: StyleDiagnosticCode::TooManyCombinations,
                span: 0..literal.len(),
                token: canonical.clone(),
                message: "Style table exceeds 65,535 distinct class combinations.".to_owned(),
                suggestion: None,
                edit: None,
            }]
        })?;
        let tokens: Vec<String> = canonical
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect();
        let transition = parse_class_transition(&canonical);
        let locations = location.into_iter().collect();
        self.entries.push(NumberedStyleEntry {
            id: next_id,
            classes: canonical.clone(),
            tokens,
            locations,
            transition,
        });
        self.canonical_to_id.insert(canonical, next_id);
        Ok(i32::from(next_id))
    }

    /// Enumerate all Cartesian combinations of conditional `class` segments (`<= 256`, `PUI502`).
    pub fn enumerate_conditional_segments(
        &mut self,
        segments: &[ClassSegment],
        location: Option<StyleLocation>,
    ) -> Result<Vec<EnumeratedClassCombination>, Vec<StyleDiagnostic>> {
        let mut choice_lists: Vec<Vec<&str>> = Vec::with_capacity(segments.len());
        let mut total: usize = 1;
        for seg in segments {
            let choices: Vec<&str> = match seg {
                ClassSegment::Static(s) => vec![s.as_str()],
                ClassSegment::Optional(s) => vec!["", s.as_str()],
                ClassSegment::Branches(bs) => {
                    if bs.is_empty() {
                        vec![""]
                    } else {
                        bs.iter().map(String::as_str).collect()
                    }
                }
            };
            total = total.saturating_mul(choices.len());
            if total > MAX_CONDITIONAL_COMBINATIONS {
                return Err(vec![StyleDiagnostic {
                    code: StyleDiagnosticCode::TooManyCombinations,
                    span: 0..0,
                    token: String::new(),
                    message: format!(
                        "Conditional `class` expression expands to {total} combinations (limit is {MAX_CONDITIONAL_COMBINATIONS})."
                    ),
                    suggestion: Some(
                        "Move continuous or high-cardinality properties into `style={{ ... }}`."
                            .to_owned(),
                    ),
                    edit: None,
                }]);
            }
            choice_lists.push(choices);
        }

        let mut combos = Vec::with_capacity(total);
        let mut indices = vec![0usize; choice_lists.len()];
        let mut all_diags = Vec::new();
        for _ in 0..total {
            let mut combined = String::new();
            for (seg_idx, &choice_idx) in indices.iter().enumerate() {
                let part = choice_lists[seg_idx][choice_idx].trim();
                if !part.is_empty() {
                    if !combined.is_empty() {
                        combined.push(' ');
                    }
                    combined.push_str(part);
                }
            }
            match self.number_class_literal(&combined, location.clone()) {
                Ok(style_id) => {
                    combos.push(EnumeratedClassCombination {
                        branch_indices: indices.clone(),
                        combined_literal: combined,
                        style_id,
                    });
                }
                Err(mut d) => all_diags.append(&mut d),
            }

            // Increment mixed-radix odometer (rightmost segment varies fastest).
            for seg_idx in (0..indices.len()).rev() {
                indices[seg_idx] += 1;
                if indices[seg_idx] < choice_lists[seg_idx].len() {
                    break;
                }
                indices[seg_idx] = 0;
            }
        }

        if !all_diags.is_empty() {
            return Err(all_diags);
        }
        Ok(combos)
    }

    /// Finalize numbering and serialize `styles.json` for PocketJS's tools (`D11`).
    #[must_use]
    pub fn finish(self, image_paths: &[String]) -> NumberedStyles {
        let styles_json = encode_styles_json(&self.entries, image_paths);
        NumberedStyles {
            entries: self.entries,
            ids: self.canonical_to_id,
            styles_json,
        }
    }
}

/// Serialize numbered class entries and static image paths as `styles.json` (`D11`).
#[must_use]
pub fn encode_styles_json(entries: &[NumberedStyleEntry], image_paths: &[String]) -> String {
    let mut out = String::with_capacity(256 + entries.len() * 96 + image_paths.len() * 32);
    out.push_str("{\"version\":1,\"count\":");
    out.push_str(&entries.len().to_string());
    out.push_str(",\"styles\":[");
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        out.push_str(&entry.id.to_string());
        out.push_str(",\"classes\":\"");
        push_json_escaped(&mut out, &entry.classes);
        out.push_str("\",\"tokens\":[");
        for (ti, tok) in entry.tokens.iter().enumerate() {
            if ti > 0 {
                out.push(',');
            }
            out.push('"');
            push_json_escaped(&mut out, tok);
            out.push('"');
        }
        out.push_str("],\"locations\":[");
        for (li, loc) in entry.locations.iter().enumerate() {
            if li > 0 {
                out.push(',');
            }
            out.push_str("{\"file\":\"");
            push_json_escaped(&mut out, &loc.file);
            out.push_str("\",\"line\":");
            out.push_str(&loc.line.to_string());
            out.push_str(",\"column\":");
            out.push_str(&loc.column.to_string());
            out.push_str(",\"endLine\":");
            out.push_str(&loc.end_line.to_string());
            out.push_str(",\"endColumn\":");
            out.push_str(&loc.end_column.to_string());
            out.push('}');
        }
        out.push_str("]}");
    }
    out.push_str("],\"images\":[");
    for (idx, path) in image_paths.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        out.push_str(&idx.to_string());
        out.push_str(",\"path\":\"");
        push_json_escaped(&mut out, path);
        out.push_str("\"}");
    }
    out.push_str("]}");
    out
}

/// Validate and summarize a `styles.json` file (`qjsc ui inspect`).
pub fn inspect_styles_json(json: &str) -> Result<StylesJsonSummary, String> {
    let trimmed = json.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err("styles.json: expected a JSON object".to_owned());
    }
    let version = extract_json_u32_field(trimmed, "version")
        .ok_or_else(|| "styles.json: missing integer `version` field".to_owned())?;
    let styles_arr = extract_json_array_for_key(trimmed, "styles")
        .ok_or_else(|| "styles.json: missing `styles` array".to_owned())?;
    let entry_count = extract_json_u32_field(trimmed, "count")
        .unwrap_or_else(|| count_top_level_objects(styles_arr));
    let image_count =
        extract_json_array_for_key(trimmed, "images").map_or(0, count_top_level_objects);
    Ok(StylesJsonSummary {
        version,
        entry_count,
        image_count,
        bytes: json.len(),
    })
}

fn extract_json_u32_field(json: &str, key: &str) -> Option<u32> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let digits = rest[colon + 1..].trim_start();
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    digits[..end].parse::<u32>().ok()
}

fn extract_json_array_for_key<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    if !after_colon.starts_with('[') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (i, ch) in after_colon.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after_colon[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn count_top_level_objects(array_json: &str) -> u32 {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    let mut count = 0u32;
    for ch in array_json.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '[' | '{' => {
                if ch == '{' && depth == 1 {
                    count = count.saturating_add(1);
                }
                depth += 1;
            }
            ']' | '}' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    count
}

fn parse_json_string_array(array_json: &str) -> Result<Vec<String>, String> {
    let trimmed = array_json.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Err("expected JSON string array".to_owned());
    }
    let mut out = Vec::new();
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut chars = inner.chars().peekable();
    loop {
        while chars
            .peek()
            .is_some_and(|c| c.is_ascii_whitespace() || *c == ',')
        {
            chars.next();
        }
        let Some(&next) = chars.peek() else {
            break;
        };
        if next != '"' {
            return Err(format!(
                "expected string literal in JSON array, found `{next}`"
            ));
        }
        chars.next(); // opening quote
        let mut s = String::new();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '"' {
                closed = true;
                break;
            }
            if ch == '\\' {
                let esc = chars
                    .next()
                    .ok_or_else(|| "unterminated escape in JSON string".to_owned())?;
                match esc {
                    '"' => s.push('"'),
                    '\\' => s.push('\\'),
                    '/' => s.push('/'),
                    'n' => s.push('\n'),
                    'r' => s.push('\r'),
                    't' => s.push('\t'),
                    other => s.push(other),
                }
            } else {
                s.push(ch);
            }
        }
        if !closed {
            return Err("unterminated string in JSON array".to_owned());
        }
        out.push(s);
    }
    Ok(out)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let ab: Vec<char> = a.chars().collect();
    let bb: Vec<char> = b.chars().collect();
    if ab.is_empty() {
        return bb.len();
    }
    if bb.is_empty() {
        return ab.len();
    }
    let mut prev: Vec<usize> = (0..=bb.len()).collect();
    let mut curr = vec![0usize; bb.len() + 1];
    for (i, &ca) in ab.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bb.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bb.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(file: &str, line: u32, col: u32) -> StyleLocation {
        StyleLocation {
            file: file.to_owned(),
            line,
            column: col,
            end_line: line,
            end_column: col + 10,
        }
    }

    #[test]
    fn canonical_dedup_and_locations() {
        let mut num = StyleNumberer::new();
        let a = num
            .number_class_literal("p-4 flex bg-slate-900", Some(loc("app.tsx", 10, 5)))
            .unwrap();
        let b = num
            .number_class_literal("bg-slate-900 flex p-4 flex", Some(loc("app.tsx", 20, 9)))
            .unwrap();
        assert_eq!(a, 0);
        assert_eq!(b, 0);
        assert_eq!(
            num.number_class_literal("   ", None).unwrap(),
            STYLE_ID_NONE
        );
        let finished = num.finish(&["icons/clock.png".to_owned()]);
        assert_eq!(finished.entries.len(), 1);
        assert_eq!(finished.entries[0].classes, "bg-slate-900 flex p-4");
        assert_eq!(finished.entries[0].locations.len(), 2);
        let summary = inspect_styles_json(&finished.styles_json).unwrap();
        assert_eq!(summary.version, 1);
        assert_eq!(summary.entry_count, 1);
        assert_eq!(summary.image_count, 1);
    }

    #[test]
    fn variants_reject_hover_and_allow_focus_active() {
        let mut num = StyleNumberer::new();
        assert!(
            num.number_class_literal("bg-slate-800 focus:bg-slate-700 active:bg-slate-600", None)
                .is_ok()
        );
        let err = num
            .number_class_literal("bg-slate-800 hover:bg-slate-700 md:p-4", None)
            .unwrap_err();
        assert_eq!(err.len(), 2);
        assert_eq!(err[0].code, StyleDiagnosticCode::UnsupportedVariant);
        assert_eq!(err[0].suggestion.as_deref(), Some("focus:bg-slate-700"));
        assert_eq!(err[1].code, StyleDiagnosticCode::UnsupportedVariant);
    }

    #[test]
    fn optional_vocabulary_reports_pui503_with_suggestion() {
        let vocab = StyleVocabulary::parse(
            r#"{"classes":["flex","items-center","p-4","bg-slate-900"],"arbitraryPrefixes":["w-","bg-"]}"#,
        )
        .unwrap();
        let mut num = StyleNumberer::with_vocabulary(Some(vocab));
        assert!(
            num.number_class_literal("flex items-center p-4 w-[120px] focus:bg-[#112233]", None)
                .is_ok()
        );
        let err = num
            .number_class_literal("flex itms-center p-4", None)
            .unwrap_err();
        assert_eq!(err.len(), 1);
        assert_eq!(err[0].code, StyleDiagnosticCode::UnknownUtility);
        assert_eq!(err[0].suggestion.as_deref(), Some("items-center"));
    }

    #[test]
    fn conditional_cartesian_enforces_256_limit() {
        let mut num = StyleNumberer::new();
        let ok = num
            .enumerate_conditional_segments(
                &[
                    ClassSegment::Static("flex".to_owned()),
                    ClassSegment::Optional("bg-blue-500".to_owned()),
                    ClassSegment::Branches(vec!["p-2".to_owned(), "p-4".to_owned()]),
                ],
                None,
            )
            .unwrap();
        assert_eq!(ok.len(), 4);

        let too_many: Vec<ClassSegment> = (0..9)
            .map(|i| ClassSegment::Optional(format!("p-{i}")))
            .collect();
        let err = num
            .enumerate_conditional_segments(&too_many, None)
            .unwrap_err();
        assert_eq!(err.len(), 1);
        assert_eq!(err[0].code, StyleDiagnosticCode::TooManyCombinations);
    }
}
