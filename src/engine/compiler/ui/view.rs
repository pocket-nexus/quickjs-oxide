//! Incremental view, event-handler (`PUI4xx`), Tailwind/DCST style (`PUI5xx`),
//! control-flow/list region, and subscription (`PUI610`, `PUI620`) compiler
//! (`docs/perceus-ui/implementation.md` Sections 2.6-2.9, 4, 5).

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::ast::{
    BinaryOp, UiArrayElem, UiArrowBody, UiBindingPattern, UiCallArg, UiExpr, UiForInit, UiJsxAttr,
    UiJsxAttrValue, UiJsxChild, UiJsxNode, UiObjProp, UiParam, UiStmt, UnaryOp, UpdateOp,
    VarDeclKind,
};
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiFixEdit, UiSpan, push_json_escaped};
use crate::engine::compiler::ui::dirty::{DirtyAllocation, DirtyMask};
use crate::engine::compiler::ui::model::{
    FlatArgShape, FlatScalarKind, ModelLayout, ModelType, classify_flat_arg_type,
    inline_encode_expr, is_focus_wrapper,
};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, PortMemberKind, ResolvedSymbol,
};
use crate::engine::compiler::ui::report::ComponentSlotReport;
use crate::engine::compiler::ui::summary::{
    LocalFieldKind, ModelPath, ProgramSummaries, is_impure_global_call,
};
use crate::engine::compiler::ui::tx::{
    CompiledLens, CompiledTransactions, LensKind, infer_default_key_field, push_tpl_escaped,
    quote_js_str, sanitize_ident,
};

/// Maximum static conditional class combinations per `class={...}` site (`PUI502`).
const MAX_CLASS_COMBINATIONS: usize = 256;

/// Encoding strategy for host UI operations (`implementation.md` Section 7.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostEncoding {
    /// Direct calls (`ui.createNode`, `ui.setStyle`, `ui.setProp`, `ui.setText`, ...).
    #[default]
    Direct,
    /// Batched integer command buffer flushed once at the end of `view()`.
    CommandBuffer,
}

// ============================================================================
// Style Adapter & DCST v2 Binary Serializer (`PUI501`..`PUI503`)
// ============================================================================

/// Compiled style table (`styles.bin` in `DCST` v2 format + `style-manifest.json`).
#[derive(Clone, Debug)]
pub struct CompiledStyleTable {
    /// Interned normalized class strings in deterministic ID order `0..entries.len()`.
    pub entries: Vec<String>,
    pub class_to_id: BTreeMap<String, i32>,
    /// Interned static image resource names -> non-negative texture handle `0..`.
    pub image_resources: Vec<String>,
    pub image_to_id: BTreeMap<String, i32>,
    /// Theme custom class aliases defined via `defineTheme({ classes: { ... } })`.
    pub theme_classes: BTreeMap<String, String>,
    pub theme_colors: BTreeSet<String>,
    pub theme_animations: BTreeSet<String>,
}

impl CompiledStyleTable {
    #[must_use]
    pub fn from_program(prog: &LinkedProgram) -> Self {
        let mut table = Self {
            entries: Vec::new(),
            class_to_id: BTreeMap::new(),
            image_resources: Vec::new(),
            image_to_id: BTreeMap::new(),
            theme_classes: BTreeMap::new(),
            theme_colors: BTreeSet::new(),
            theme_animations: BTreeSet::new(),
        };
        table.extract_theme_tokens(prog);
        table
    }

    fn extract_theme_tokens(&mut self, prog: &LinkedProgram) {
        for c in &prog.consts {
            if let UiExpr::Call { callee, args, .. } = c.init.peel_parens()
                && matches!(
                    prog.resolve_member_symbol(c.module_id, callee),
                    Some(ResolvedSymbol::Intrinsic(IntrinsicKind::DefineTheme))
                )
                && let Some(UiCallArg::Expr(arg0)) = args.first()
                && let UiExpr::Object(props, _) = arg0.peel_parens()
            {
                for p in props {
                    if let UiObjProp::KeyVal { key, value, .. } = p
                        && let UiExpr::Object(inner, _) = value.peel_parens()
                    {
                        for ip in inner {
                            if let UiObjProp::KeyVal {
                                key: ikey,
                                value: ival,
                                ..
                            } = ip
                            {
                                match key.as_str() {
                                    "classes" => {
                                        let expanded = match ival.peel_parens() {
                                            UiExpr::String(s, _) => s.clone(),
                                            _ => String::new(),
                                        };
                                        self.theme_classes.insert(ikey.clone(), expanded);
                                    }
                                    "colors" => {
                                        self.theme_colors.insert(ikey.clone());
                                    }
                                    "animations" | "keyframes" => {
                                        self.theme_animations.insert(ikey.clone());
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Validate all tokens of `raw_class_str` (`PUI501`, `PUI503`) and return its deterministic `styleId`
    /// (`-1` when empty).
    pub fn validate_and_intern(
        &mut self,
        prog: &mut LinkedProgram,
        mod_id: ModuleId,
        attr_span: Span,
        raw_class_str: &str,
    ) -> i32 {
        let mut normalized_tokens = Vec::new();
        for tok in raw_class_str.split_ascii_whitespace() {
            if tok.is_empty() {
                continue;
            }
            if let Some(expanded) = self.theme_classes.get(tok).cloned() {
                for sub in expanded.split_ascii_whitespace() {
                    if !sub.is_empty() {
                        normalized_tokens.push(sub.to_owned());
                    }
                }
                continue;
            }
            if !self.validate_tailwind_token(prog, mod_id, attr_span, raw_class_str, tok) {
                continue;
            }
            normalized_tokens.push(tok.to_owned());
        }
        if normalized_tokens.is_empty() {
            return -1;
        }
        let canonical = normalized_tokens.join(" ");
        if let Some(&id) = self.class_to_id.get(&canonical) {
            return id;
        }
        let id = self.entries.len() as i32;
        self.entries.push(canonical.clone());
        self.class_to_id.insert(canonical, id);
        id
    }

    pub fn intern_image_resource(&mut self, name: &str) -> i32 {
        if name.is_empty() {
            return -1;
        }
        if let Some(&id) = self.image_to_id.get(name) {
            return id;
        }
        let id = self.image_resources.len() as i32;
        self.image_resources.push(name.to_owned());
        self.image_to_id.insert(name.to_owned(), id);
        id
    }

    fn validate_tailwind_token(
        &self,
        prog: &mut LinkedProgram,
        mod_id: ModuleId,
        attr_span: Span,
        full_attr_str: &str,
        tok: &str,
    ) -> bool {
        // Split variant prefixes `variant:utility`, ignoring `:` inside `[...]` arbitrary values!
        let (variants, base) = split_tailwind_variants(tok);
        for v in &variants {
            if *v != "focus" && *v != "active" {
                let sp = prog.span_of(mod_id, attr_span);
                prog.diagnostics.push(UiDiagnostic::error(
                    "PUI501",
                    sp,
                    format!(
                        "Unsupported style variant `{v}:` in `{tok}`; Perceus-UI supports only `focus:` and `active:`."
                    ),
                    format!(
                        "Remove `{v}:` (or switch to `focus:{base}` / `active:{base}`, or handle state via `cx(...)`)."
                    ),
                ));
                return false;
            }
        }

        if is_valid_tailwind_utility(base, &self.theme_colors, &self.theme_animations) {
            return true;
        }

        let suggestion = closest_tailwind_utility(base);
        let replacement_tok = if variants.is_empty() {
            suggestion.clone()
        } else {
            format!("{}:{suggestion}", variants.join(":"))
        };
        let sp = prog.span_of(mod_id, attr_span);
        let replaced_full = full_attr_str.replace(tok, &replacement_tok);
        let fix = UiFixEdit {
            description: format!("Replace unknown class `{tok}` with `{replacement_tok}`"),
            span: sp.clone(),
            replacement: format!("\"{replaced_full}\""),
        };
        prog.diagnostics.push(
            UiDiagnostic::error(
                "PUI503",
                sp,
                format!("Unknown Tailwind class `{tok}`."),
                format!("Did you mean `{replacement_tok}`?"),
            )
            .with_fix(fix),
        );
        false
    }

    /// Serialize `DCST` v2 binary style table using the byte-for-byte PocketJS `DCST` encoder.
    #[must_use]
    pub fn to_dcst_bytes(&self) -> Vec<u8> {
        let mut compiler = super::style::StyleCompiler::new();
        let mut records = Vec::with_capacity(self.entries.len());
        for cls in &self.entries {
            let rec = match compiler.parse_class_literal(cls) {
                Ok(rec) => rec,
                Err(_) => {
                    // Keep index alignment 1:1 with `self.entries` if an extended Tailwind token
                    // (such as `ring-2` or a custom theme token) was accepted by the validator.
                    let supported: Vec<&str> = cls
                        .split_ascii_whitespace()
                        .filter(|tok| compiler.parse_class_literal(tok).is_ok())
                        .collect();
                    if supported.is_empty() {
                        super::style::StyleRecord::default()
                    } else {
                        compiler
                            .parse_class_literal(&supported.join(" "))
                            .unwrap_or_default()
                    }
                }
            };
            records.push(rec);
        }
        let anims = compiler
            .finish()
            .map(|compiled| compiled.anims)
            .unwrap_or_default();
        super::style::encode_style_table(&records, &anims).unwrap_or_else(|_| {
            super::style::encode_style_table(&[], &[]).expect("empty DCST v2 header")
        })
    }

    /// Deterministic JSON style manifest mapping `styleId -> classString`.
    #[must_use]
    pub fn to_manifest_json(&self) -> String {
        let mut out = String::from("{\"format\":\"DCST\",\"version\":2,\"styles\":[");
        for (i, cls) in self.entries.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"id\":");
            out.push_str(&i.to_string());
            out.push_str(",\"class\":\"");
            push_json_escaped(&mut out, cls);
            out.push_str("\"}");
        }
        out.push_str("],\"images\":[");
        for (i, img) in self.image_resources.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"id\":");
            out.push_str(&i.to_string());
            out.push_str(",\"src\":\"");
            push_json_escaped(&mut out, img);
            out.push_str("\"}");
        }
        out.push_str("]}");
        out
    }
}

fn split_tailwind_variants(tok: &str) -> (Vec<&str>, &str) {
    let mut variants = Vec::new();
    let mut bracket_depth = 0usize;
    let mut seg_start = 0usize;
    for (i, b) in tok.bytes().enumerate() {
        match b {
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b':' if bracket_depth == 0 => {
                variants.push(&tok[seg_start..i]);
                seg_start = i + 1;
            }
            _ => {}
        }
    }
    (variants, &tok[seg_start..])
}

const KNOWN_EXACT_TAILWIND: &[&str] = &[
    // Display & Flex
    "block",
    "inline-block",
    "inline",
    "flex",
    "inline-flex",
    "hidden",
    "flex-row",
    "flex-row-reverse",
    "flex-col",
    "flex-col-reverse",
    "flex-wrap",
    "flex-wrap-reverse",
    "flex-nowrap",
    "flex-1",
    "flex-auto",
    "flex-initial",
    "flex-none",
    "grow",
    "grow-0",
    "flex-grow",
    "flex-grow-0",
    "shrink",
    "shrink-0",
    "flex-shrink",
    "flex-shrink-0",
    // Alignment
    "items-start",
    "items-end",
    "items-center",
    "items-baseline",
    "items-stretch",
    "justify-start",
    "justify-end",
    "justify-center",
    "justify-between",
    "justify-around",
    "justify-evenly",
    "self-auto",
    "self-start",
    "self-end",
    "self-center",
    "self-stretch",
    "self-baseline",
    "content-start",
    "content-end",
    "content-center",
    "content-between",
    "content-around",
    // Position & Overflow
    "static",
    "fixed",
    "absolute",
    "relative",
    "sticky",
    "inset-0",
    "inset-auto",
    "overflow-auto",
    "overflow-hidden",
    "overflow-visible",
    "overflow-scroll",
    "overflow-x-auto",
    "overflow-y-auto",
    "overflow-x-hidden",
    "overflow-y-hidden",
    // Typography
    "text-xs",
    "text-sm",
    "text-base",
    "text-lg",
    "text-xl",
    "text-2xl",
    "text-3xl",
    "text-4xl",
    "text-5xl",
    "text-6xl",
    "font-thin",
    "font-extralight",
    "font-light",
    "font-normal",
    "font-medium",
    "font-semibold",
    "font-bold",
    "font-extrabold",
    "font-black",
    "font-sans",
    "font-serif",
    "font-mono",
    "italic",
    "not-italic",
    "underline",
    "overline",
    "line-through",
    "no-underline",
    "uppercase",
    "lowercase",
    "capitalize",
    "normal-case",
    "truncate",
    "text-ellipsis",
    "text-clip",
    "text-left",
    "text-center",
    "text-right",
    "text-justify",
    "whitespace-normal",
    "whitespace-nowrap",
    "whitespace-pre",
    "whitespace-pre-line",
    "whitespace-pre-wrap",
    "tabular-nums",
    "select-none",
    "select-text",
    "select-all",
    // Borders, Radius, Shadows
    "rounded",
    "rounded-none",
    "rounded-sm",
    "rounded-md",
    "rounded-lg",
    "rounded-xl",
    "rounded-2xl",
    "rounded-3xl",
    "rounded-full",
    "border",
    "border-0",
    "border-2",
    "border-4",
    "border-8",
    "border-t",
    "border-r",
    "border-b",
    "border-l",
    "border-solid",
    "border-dashed",
    "border-dotted",
    "border-none",
    "ring",
    "ring-0",
    "ring-1",
    "ring-2",
    "ring-4",
    "ring-8",
    "ring-inset",
    "shadow",
    "shadow-none",
    "shadow-sm",
    "shadow-md",
    "shadow-lg",
    "shadow-xl",
    "shadow-2xl",
    "shadow-inner",
    // Transitions & Transforms & Interactivity
    "transition",
    "transition-none",
    "transition-all",
    "transition-colors",
    "transition-opacity",
    "transition-shadow",
    "transition-transform",
    "ease-linear",
    "ease-in",
    "ease-out",
    "ease-in-out",
    "animate-none",
    "animate-spin",
    "animate-ping",
    "animate-pulse",
    "animate-bounce",
    "cursor-auto",
    "cursor-default",
    "cursor-pointer",
    "cursor-not-allowed",
    "pointer-events-none",
    "pointer-events-auto",
    "aspect-auto",
    "aspect-square",
    "aspect-video",
    // Gradients
    "bg-none",
    "bg-gradient-to-t",
    "bg-gradient-to-tr",
    "bg-gradient-to-r",
    "bg-gradient-to-br",
    "bg-gradient-to-b",
    "bg-gradient-to-bl",
    "bg-gradient-to-l",
    "bg-gradient-to-tl",
];

const TAILWIND_COLOR_FAMILIES: &[&str] = &[
    "slate", "gray", "zinc", "neutral", "stone", "red", "orange", "amber", "yellow", "lime",
    "green", "emerald", "teal", "cyan", "sky", "blue", "indigo", "violet", "purple", "fuchsia",
    "pink", "rose",
];

const TAILWIND_COLOR_SHADES: &[&str] = &[
    "50", "100", "200", "300", "400", "500", "600", "700", "800", "900", "950",
];

fn is_valid_tailwind_utility(
    base: &str,
    theme_colors: &BTreeSet<String>,
    theme_animations: &BTreeSet<String>,
) -> bool {
    if KNOWN_EXACT_TAILWIND.contains(&base) {
        return true;
    }
    let unsigned = base.strip_prefix('-').unwrap_or(base);

    // Spacing & Insets (`p-*`, `px-*`, `py-*`, `pt-*`, `pr-*`, `pb-*`, `pl-*`, `m-*`, `gap-*`, `inset-*`, `top-*`, ...)
    for pfx in [
        "p-",
        "px-",
        "py-",
        "pt-",
        "pr-",
        "pb-",
        "pl-",
        "ps-",
        "pe-",
        "m-",
        "mx-",
        "my-",
        "mt-",
        "mr-",
        "mb-",
        "ml-",
        "ms-",
        "me-",
        "gap-",
        "gap-x-",
        "gap-y-",
        "space-x-",
        "space-y-",
        "inset-",
        "inset-x-",
        "inset-y-",
        "top-",
        "right-",
        "bottom-",
        "left-",
        "translate-x-",
        "translate-y-",
        "translate-z-",
    ] {
        if let Some(rest) = unsigned.strip_prefix(pfx)
            && is_valid_spacing_or_size_scale(rest, false)
        {
            return true;
        }
    }

    // Sizing (`w-*`, `h-*`, `size-*`, `min-w-*`, `max-w-*`, `min-h-*`, `max-h-*`, `basis-*`)
    for pfx in [
        "w-", "h-", "size-", "min-w-", "max-w-", "min-h-", "max-h-", "basis-",
    ] {
        if let Some(rest) = base.strip_prefix(pfx)
            && is_valid_spacing_or_size_scale(rest, true)
        {
            return true;
        }
    }

    // Colors (`bg-*`, `text-*`, `border-*`, `ring-*`, `from-*`, `via-*`, `to-*`, `accent-*`, `placeholder-*`)
    for pfx in [
        "bg-",
        "text-",
        "border-",
        "border-t-",
        "border-r-",
        "border-b-",
        "border-l-",
        "ring-",
        "from-",
        "via-",
        "to-",
        "accent-",
        "placeholder-",
    ] {
        if let Some(rest) = base.strip_prefix(pfx)
            && is_valid_color_value(rest, theme_colors)
        {
            return true;
        }
    }

    // Arbitrary text size `text-[14px]`
    if let Some(rest) = base.strip_prefix("text-")
        && is_bracket_arbitrary(rest)
    {
        return true;
    }

    // Rounded side/corner (`rounded-t-*`, `rounded-b-*`, `rounded-l-*`, `rounded-r-*`, `rounded-[...]`)
    for pfx in [
        "rounded-t",
        "rounded-r",
        "rounded-b",
        "rounded-l",
        "rounded-tl",
        "rounded-tr",
        "rounded-bl",
        "rounded-br",
        "rounded-",
    ] {
        if let Some(rest) = base.strip_prefix(pfx)
            && (rest.is_empty()
                || matches!(
                    rest.strip_prefix('-').unwrap_or(rest),
                    "none" | "sm" | "md" | "lg" | "xl" | "2xl" | "3xl" | "full"
                )
                || is_bracket_arbitrary(rest.strip_prefix('-').unwrap_or(rest)))
        {
            return true;
        }
    }

    // Border widths (`border-t-2`, `border-x-2`, `border-[1px]`)
    for pfx in [
        "border-x", "border-y", "border-t", "border-r", "border-b", "border-l", "border",
    ] {
        if let Some(rest) = base.strip_prefix(pfx) {
            let tail = rest.strip_prefix('-').unwrap_or(rest);
            if matches!(tail, "" | "0" | "1" | "2" | "4" | "8") || is_bracket_arbitrary(tail) {
                return true;
            }
        }
    }

    // Opacity, Z-index, Order, Leading, Tracking, Duration, Delay, Scale, Rotate, Skew, Perspective
    if let Some(rest) = base.strip_prefix("opacity-")
        && (rest.parse::<u32>().is_ok_and(|n| n <= 100) || is_bracket_arbitrary(rest))
    {
        return true;
    }
    if let Some(rest) = unsigned.strip_prefix("z-")
        && (rest == "auto"
            || rest.parse::<u32>().is_ok_and(|n| n <= 100)
            || is_bracket_arbitrary(rest))
    {
        return true;
    }
    if let Some(rest) = unsigned.strip_prefix("order-")
        && (matches!(rest, "first" | "last" | "none") || rest.parse::<u32>().is_ok_and(|n| n <= 12))
    {
        return true;
    }
    if let Some(rest) = base.strip_prefix("leading-")
        && (matches!(
            rest,
            "none"
                | "tight"
                | "snug"
                | "normal"
                | "relaxed"
                | "loose"
                | "3"
                | "4"
                | "5"
                | "6"
                | "7"
                | "8"
                | "9"
                | "10"
        ) || is_bracket_arbitrary(rest))
    {
        return true;
    }
    if let Some(rest) = base.strip_prefix("tracking-")
        && (matches!(
            rest,
            "tighter" | "tight" | "normal" | "wide" | "wider" | "widest"
        ) || is_bracket_arbitrary(rest))
    {
        return true;
    }
    for pfx in ["duration-", "delay-"] {
        if let Some(rest) = base.strip_prefix(pfx)
            && (rest.parse::<u32>().is_ok_and(|n| n <= 5000) || is_bracket_arbitrary(rest))
        {
            return true;
        }
    }
    for pfx in ["scale-", "scale-x-", "scale-y-"] {
        if let Some(rest) = unsigned.strip_prefix(pfx)
            && (rest.parse::<u32>().is_ok_and(|n| n <= 300) || is_bracket_arbitrary(rest))
        {
            return true;
        }
    }
    for pfx in [
        "rotate-",
        "rotate-x-",
        "rotate-y-",
        "rotate-z-",
        "skew-x-",
        "skew-y-",
        "perspective-",
    ] {
        if let Some(rest) = unsigned.strip_prefix(pfx)
            && (rest.parse::<u32>().is_ok_and(|n| n <= 360) || is_bracket_arbitrary(rest))
        {
            return true;
        }
    }
    if let Some(rest) = base.strip_prefix("origin-")
        && matches!(
            rest,
            "center"
                | "top"
                | "top-right"
                | "right"
                | "bottom-right"
                | "bottom"
                | "bottom-left"
                | "left"
                | "top-left"
        )
    {
        return true;
    }
    if let Some(rest) = base.strip_prefix("animate-")
        && (theme_animations.contains(rest) || is_bracket_arbitrary(rest))
    {
        return true;
    }
    false
}

fn is_bracket_arbitrary(s: &str) -> bool {
    s.len() >= 3 && s.starts_with('[') && s.ends_with(']')
}

fn is_valid_spacing_or_size_scale(s: &str, allow_size_keywords: bool) -> bool {
    if is_bracket_arbitrary(s) {
        return true;
    }
    if matches!(
        s,
        "0" | "px"
            | "0.5"
            | "1"
            | "1.5"
            | "2"
            | "2.5"
            | "3"
            | "3.5"
            | "4"
            | "5"
            | "6"
            | "7"
            | "8"
            | "9"
            | "10"
            | "11"
            | "12"
            | "14"
            | "16"
            | "20"
            | "24"
            | "28"
            | "32"
            | "36"
            | "40"
            | "44"
            | "48"
            | "52"
            | "56"
            | "60"
            | "64"
            | "72"
            | "80"
            | "96"
            | "auto"
            | "full"
            | "1/2"
            | "1/3"
            | "2/3"
            | "1/4"
            | "2/4"
            | "3/4"
            | "1/5"
            | "2/5"
            | "3/5"
            | "4/5"
            | "1/6"
            | "5/6"
    ) {
        return true;
    }
    if allow_size_keywords
        && matches!(
            s,
            "screen"
                | "svw"
                | "svh"
                | "min"
                | "max"
                | "fit"
                | "none"
                | "xs"
                | "sm"
                | "md"
                | "lg"
                | "xl"
                | "2xl"
                | "3xl"
                | "4xl"
                | "5xl"
                | "6xl"
                | "7xl"
        )
    {
        return true;
    }
    false
}

fn is_valid_color_value(s: &str, theme_colors: &BTreeSet<String>) -> bool {
    let base = match s.split_once('/') {
        Some((c, alpha)) => {
            if !(alpha.parse::<u32>().is_ok_and(|n| n <= 100) || is_bracket_arbitrary(alpha)) {
                return false;
            }
            c
        }
        None => s,
    };
    if is_bracket_arbitrary(base) {
        return true;
    }
    if matches!(
        base,
        "transparent"
            | "current"
            | "inherit"
            | "black"
            | "white"
            | "primary"
            | "secondary"
            | "surface"
            | "muted"
            | "danger"
            | "success"
            | "warning"
    ) || theme_colors.contains(base)
    {
        return true;
    }
    if let Some((family, shade)) = base.rsplit_once('-')
        && (TAILWIND_COLOR_FAMILIES.contains(&family) || theme_colors.contains(family))
        && TAILWIND_COLOR_SHADES.contains(&shade)
    {
        return true;
    }
    false
}

fn closest_tailwind_utility(unknown: &str) -> String {
    let mut candidates: Vec<String> = KNOWN_EXACT_TAILWIND
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    for p in ["p-", "px-", "py-", "m-", "gap-", "w-", "h-"] {
        for n in ["0", "1", "2", "3", "4", "6", "8", "full"] {
            candidates.push(format!("{p}{n}"));
        }
    }
    for p in ["bg-", "text-", "border-"] {
        candidates.push(format!("{p}white"));
        candidates.push(format!("{p}black"));
        for fam in ["slate", "gray", "red", "green", "blue"] {
            for sh in ["100", "500", "700", "900"] {
                candidates.push(format!("{p}{fam}-{sh}"));
            }
        }
    }

    let mut best = "flex".to_owned();
    let mut best_dist = usize::MAX;
    for cand in &candidates {
        let d = levenshtein(unknown, cand);
        if d < best_dist {
            best_dist = d;
            best.clone_from(cand);
        }
    }
    best
}

fn levenshtein(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut prev: Vec<usize> = (0..=bb.len()).collect();
    let mut curr = vec![0usize; bb.len() + 1];
    for (i, &ac) in ab.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in bb.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bb.len()]
}

/// Map a dynamic `style={{ prop: val }}` key to its canonical PocketJS host `propId`.
#[must_use]
pub fn host_style_prop_id(name: &str) -> Option<i32> {
    let canonical = match name {
        "w" => "width",
        "h" => "height",
        "minWidth" => "minW",
        "minHeight" => "minH",
        "maxWidth" => "maxW",
        "maxHeight" => "maxH",
        "left" | "x" => "insetL",
        "top" | "y" => "insetT",
        "right" => "insetR",
        "bottom" => "insetB",
        "backgroundColor" | "bg" => "bgColor",
        "color" => "textColor",
        "borderRadius" => "radius",
        "padding" | "paddingTop" => "paddingT",
        "paddingRight" => "paddingR",
        "paddingBottom" => "paddingB",
        "paddingLeft" => "paddingL",
        "margin" | "marginTop" => "marginT",
        "marginRight" => "marginR",
        "marginBottom" => "marginB",
        "marginLeft" => "marginL",
        "flexGrow" => "grow",
        "flexShrink" => "shrink",
        other => other,
    };
    super::style::prop_by_name(canonical).map(i32::from)
}

/// Enumerate static conditional branches of a `class={expr}` attribute (`PUI502`).
/// Returns `Some(branches)` where each branch is `(Option<cond_expr_ast>, raw_class_str)` in priority order
/// (last item has `None` as fallback), or `None` if `PUI502` was emitted.
pub fn enumerate_class_branches(
    prog: &mut LinkedProgram,
    mod_id: ModuleId,
    expr: &UiExpr,
    attr_span: Span,
) -> Option<Vec<(Vec<ClassCondTerm>, String)>> {
    let mut out = Vec::new();
    if !collect_class_expr_branches(prog, mod_id, expr, &mut out) {
        let sp = prog.span_of(mod_id, attr_span);
        prog.diagnostics.push(UiDiagnostic::error(
            "PUI502",
            sp,
            "Dynamic `class` expression cannot be statically enumerated into compile-time style IDs.".to_owned(),
            "Use `cx(...)` or ternaries with static string literal branches (<= 256 combinations), or move continuous dynamic values to `style={{ ... }}`.".to_owned(),
        ));
        return None;
    }
    if out.len() > MAX_CLASS_COMBINATIONS {
        let sp = prog.span_of(mod_id, attr_span);
        prog.diagnostics.push(UiDiagnostic::error(
            "PUI502",
            sp,
            format!(
                "`class` expression expands to {} conditional combinations, exceeding the 256-combination limit.",
                out.len()
            ),
            "Split independent elements or move continuous/high-cardinality properties to `style={{ ... }}`.".to_owned(),
        ));
        return None;
    }
    Some(out)
}

#[derive(Clone, Debug)]
pub struct ClassCondTerm {
    pub expr: UiExpr,
    pub negated: bool,
}

fn collect_class_expr_branches(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    expr: &UiExpr,
    out: &mut Vec<(Vec<ClassCondTerm>, String)>,
) -> bool {
    match expr.peel_parens() {
        UiExpr::String(s, _) => {
            out.push((Vec::new(), s.clone()));
            true
        }
        UiExpr::Bool(false, _) | UiExpr::Null(_) | UiExpr::Undefined(_) => {
            out.push((Vec::new(), String::new()));
            true
        }
        UiExpr::Ident(name, _) => {
            if let Some(ResolvedSymbol::Const(cid)) = prog.resolve_value(mod_id, name) {
                return collect_class_expr_branches(prog, mod_id, &prog.consts[cid].init, out);
            }
            false
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            if let UiExpr::Bool(b, _) = cond.peel_parens() {
                return collect_class_expr_branches(
                    prog,
                    mod_id,
                    if *b { then_expr } else { else_expr },
                    out,
                );
            }
            let mut tb = Vec::new();
            let mut eb = Vec::new();
            if !collect_class_expr_branches(prog, mod_id, then_expr, &mut tb)
                || !collect_class_expr_branches(prog, mod_id, else_expr, &mut eb)
            {
                return false;
            }
            for (mut cs, s) in tb {
                cs.insert(
                    0,
                    ClassCondTerm {
                        expr: (**cond).clone(),
                        negated: false,
                    },
                );
                out.push((cs, s));
            }
            for (mut cs, s) in eb {
                cs.insert(
                    0,
                    ClassCondTerm {
                        expr: (**cond).clone(),
                        negated: true,
                    },
                );
                out.push((cs, s));
            }
            true
        }
        UiExpr::Binary {
            op: BinaryOp::Nullish | BinaryOp::Or,
            left,
            right,
            ..
        } => {
            let mut lb = Vec::new();
            if !collect_class_expr_branches(prog, mod_id, left, &mut lb) {
                return false;
            }
            if lb.len() == 1 && lb[0].0.is_empty() {
                if lb[0].1.is_empty() {
                    return collect_class_expr_branches(prog, mod_id, right, out);
                }
                out.extend(lb);
                return true;
            }
            let mut rb = Vec::new();
            if !collect_class_expr_branches(prog, mod_id, right, &mut rb) {
                return false;
            }
            for (cs, s) in lb {
                if !s.is_empty() {
                    out.push((cs, s));
                }
            }
            out.extend(rb);
            true
        }
        UiExpr::Binary {
            op: BinaryOp::And,
            left,
            right,
            ..
        } => {
            if matches!(
                left.peel_parens(),
                UiExpr::Bool(false, _) | UiExpr::Undefined(_) | UiExpr::Null(_)
            ) {
                out.push((Vec::new(), String::new()));
                return true;
            }
            if matches!(left.peel_parens(), UiExpr::Bool(true, _)) {
                return collect_class_expr_branches(prog, mod_id, right, out);
            }
            let mut rb = Vec::new();
            if !collect_class_expr_branches(prog, mod_id, right, &mut rb) {
                return false;
            }
            for (mut cs, s) in rb {
                cs.insert(
                    0,
                    ClassCondTerm {
                        expr: (**left).clone(),
                        negated: false,
                    },
                );
                out.push((cs, s));
            }
            out.push((
                vec![ClassCondTerm {
                    expr: (**left).clone(),
                    negated: true,
                }],
                String::new(),
            ));
            true
        }
        UiExpr::Call { callee, args, .. }
            if matches!(
                prog.resolve_member_symbol(mod_id, callee),
                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Cx))
            ) =>
        {
            let mut acc: Vec<(Vec<ClassCondTerm>, String)> = vec![(Vec::new(), String::new())];
            for a in args {
                let UiCallArg::Expr(ae) = a else {
                    return false;
                };
                let mut arg_branches = Vec::new();
                if !collect_class_expr_branches(prog, mod_id, ae, &mut arg_branches) {
                    return false;
                }
                let next_len = acc.len().saturating_mul(arg_branches.len());
                if next_len > MAX_CLASS_COMBINATIONS + 1 {
                    // Return > 256 items so caller emits `PUI502`
                    out.resize(MAX_CLASS_COMBINATIONS + 1, (Vec::new(), String::new()));
                    return true;
                }
                let mut next = Vec::with_capacity(next_len);
                for (c1, s1) in &acc {
                    for (c2, s2) in &arg_branches {
                        let mut cs = c1.clone();
                        cs.extend(c2.iter().cloned());
                        let combined = match (s1.is_empty(), s2.is_empty()) {
                            (true, _) => s2.clone(),
                            (_, true) => s1.clone(),
                            _ => format!("{s1} {s2}"),
                        };
                        next.push((cs, combined));
                    }
                }
                acc = next;
            }
            out.extend(acc);
            true
        }
        _ => false,
    }
}

// ============================================================================
// Incremental View, Handler, Region & Subscription Compiler
// ============================================================================

/// Output of the incremental view, handler, style, and subscription compiler.
#[derive(Clone, Debug)]
pub struct CompiledViews {
    pub ts_code: String,
    pub styles: CompiledStyleTable,
    pub component_reports: Vec<ComponentSlotReport>,
    pub subscription_sites: usize,
    pub required_capabilities: BTreeSet<String>,
    pub lenses: Vec<CompiledLens>,
    /// `(generated_fn_name, orig_module_id, orig_span, expected_unique)` for `PUI801`!
    pub ownership_obligations: Vec<(String, ModuleId, Span, bool)>,
}

/// Compile all reachable components, event handlers, regions, styles, and subscriptions
/// for the Optimized Incremental Backend.
#[allow(clippy::too_many_arguments)]
pub fn compile_views(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty: &DirtyAllocation,
    tx_out: &CompiledTransactions,
    host_encoding: HostEncoding,
    allowed_capabilities: Option<&BTreeSet<String>>,
) -> CompiledViews {
    let styles = CompiledStyleTable::from_program(prog);
    let mut required_capabilities = BTreeSet::new();
    for &pid in &prog.reachable_ports {
        required_capabilities.insert(prog.ports[pid].capability.clone());
    }

    let mut lens_map = BTreeMap::new();
    for l in &tx_out.lenses {
        lens_map.insert(l.kind.clone(), l.lens_id);
    }
    let mut dirty_list_slots = BTreeMap::new();
    for l in &tx_out.lenses {
        if let LensKind::ArrayRow {
            array_path,
            dirty_list_slot,
            ..
        } = &l.kind
        {
            dirty_list_slots.insert(array_path.clone(), *dirty_list_slot);
        }
    }

    let mut ctx = ViewCompiler {
        prog,
        layout,
        summaries,
        dirty,
        host_encoding,
        allowed_capabilities,
        styles,
        required_capabilities,
        lenses: tx_out.lenses.clone(),
        lens_map,
        dirty_list_slots,
        hoisted_defs: String::new(),
        handler_cases: Vec::new(),
        next_uid: 0,
        next_handler_id: 1,
        next_region_fn_id: 0,
        next_sub_site_id: 1,
        component_reports: Vec::new(),
        ownership_obligations: Vec::new(),
        scalar_ast_by_ts: BTreeMap::new(),
    };

    ctx.validate_all_reachable_components();

    let view_entry_code = ctx.compile_root_view_and_regions();
    let subs_code = ctx.compile_subscriptions();
    let handler_dispatch_code = ctx.emit_handler_dispatcher();

    let mut ts_code = String::new();
    ts_code.push_str(&ctx.hoisted_defs);
    ts_code.push('\n');
    ts_code.push_str(&handler_dispatch_code);
    ts_code.push('\n');
    ts_code.push_str(&subs_code);
    ts_code.push('\n');
    ts_code.push_str(&view_entry_code);

    CompiledViews {
        ts_code,
        styles: ctx.styles,
        component_reports: ctx.component_reports,
        subscription_sites: (ctx.next_sub_site_id - 1) as usize,
        required_capabilities: ctx.required_capabilities,
        lenses: ctx.lenses,
        ownership_obligations: ctx.ownership_obligations,
    }
}

/// How a variable in scope inside a view/component body maps to generated TypeScript.
#[derive(Clone, Debug)]
enum ViewBinding {
    /// Root `Model` or static struct path from root `Model` (`expr_ts`, `root_chain`, `model_type`).
    RootSlice {
        expr_ts: String,
        chain: Vec<String>,
        ty: ModelType,
    },
    /// Element of `<For each={root.arr_chain}>` (`item_ts`, `idx_ts`, `arr_chain`, `elem_type`, `key_field`, `dirty_slot`).
    RowSlice {
        item_ts: String,
        idx_ts: String,
        arr_chain: Vec<String>,
        ty: ModelType,
        key_field: Option<(String, bool)>,
        dirty_list_slot: usize,
    },
    /// Index-tracked borrow-only `const found = slice.items.find((it) => ...)` (`idx_var = -1` when not found).
    FoundArrayRow {
        arr_ts: String,
        arr_chain: Vec<String>,
        idx_var: String,
        ty: ModelType,
        key_field: Option<(String, bool)>,
        dirty_list_slot: usize,
    },
    /// Ordinary scalar/string TS expression (`p_title`, `__i`, `left`, ...).
    ScalarExpr { expr_ts: String, is_string: bool },
    /// Component `const ui = local({...})` object (`inst_var`, `fields: field -> (slot_idx, kind)`).
    LocalObj {
        inst_var: String,
        fields: BTreeMap<String, (usize, LocalFieldKind)>,
    },
    /// Passed handler prop `(handlerIdExpr, capInstExpr)`.
    HandlerProp { hid_ts: String, cinst_ts: String },
    /// Compile-time inline `Slot` (`children` or named slot prop).
    SlotProp(Box<InlineSlotPayload>),
    /// Destructured `props` alias mapping `prop_name -> ViewBinding`.
    PropsObject(BTreeMap<String, ViewBinding>),
}

#[derive(Clone, Debug)]
struct InlineSlotPayload {
    caller_mod_id: ModuleId,
    caller_env: BTreeMap<String, ViewBinding>,
    /// Either static JSX children or a parameterized arrow `(x) => <JSX/>`.
    kind: InlineSlotKind,
}

#[derive(Clone, Debug)]
enum InlineSlotKind {
    Nodes(Vec<UiJsxChild>),
    RenderFn {
        params: Vec<UiParam>,
        body: UiArrowBody,
    },
}

/// Mutable slot allocator for one instance frame (`inst`).
#[derive(Clone, Debug, Default)]
struct SlotCounter {
    node_slots: usize,
    num_slots: usize,
    cap_num_slots: usize,
    cap_str_slots: usize,
    loc_num_slots: usize,
    loc_str_slots: usize,
}

impl SlotCounter {
    fn alloc_node(&mut self) -> usize {
        let s = self.node_slots;
        self.node_slots += 1;
        s
    }

    fn alloc_num(&mut self) -> usize {
        let s = self.num_slots;
        self.num_slots += 1;
        s
    }

    fn alloc_cap_num(&mut self) -> usize {
        let s = self.cap_num_slots;
        self.cap_num_slots += 1;
        s
    }

    fn alloc_cap_str(&mut self) -> usize {
        let s = self.cap_str_slots;
        self.cap_str_slots += 1;
        s
    }
}

struct HoistedHandlerCase {
    handler_id: u16,
    body_ts: String,
}

/// Normalized renderable view tree extracted from a component body (supporting early-return `if`/`switch`!).
#[derive(Clone, Debug)]
enum NormalizedViewBody {
    /// Execute prelude binding statements (`const left = ...; const ui = local(...);`), then render `inner`.
    WithPrelude {
        stmts: Vec<UiStmt>,
        inner: Box<NormalizedViewBody>,
    },
    /// Single JSX return expression (or `null`).
    Leaf(Option<UiExpr>),
    /// Conditional early-return `if (cond) return A; else B`.
    BranchIf {
        cond: UiExpr,
        then_body: Box<NormalizedViewBody>,
        else_body: Box<NormalizedViewBody>,
    },
    /// Multi-way `switch (disc) { case t_i: return B_i; }`.
    BranchSwitch {
        disc: UiExpr,
        arms: Vec<(Option<UiExpr>, NormalizedViewBody)>,
    },
}

struct ViewCompiler<'a> {
    prog: &'a mut LinkedProgram,
    layout: &'a ModelLayout,
    summaries: &'a ProgramSummaries,
    dirty: &'a DirtyAllocation,
    host_encoding: HostEncoding,
    allowed_capabilities: Option<&'a BTreeSet<String>>,
    styles: CompiledStyleTable,
    required_capabilities: BTreeSet<String>,
    lenses: Vec<CompiledLens>,
    lens_map: BTreeMap<LensKind, u16>,
    dirty_list_slots: BTreeMap<Vec<String>, usize>,
    hoisted_defs: String,
    handler_cases: Vec<HoistedHandlerCase>,
    next_uid: usize,
    next_handler_id: u16,
    next_region_fn_id: usize,
    next_sub_site_id: u16,
    component_reports: Vec<ComponentSlotReport>,
    ownership_obligations: Vec<(String, ModuleId, Span, bool)>,
    scalar_ast_by_ts: BTreeMap<String, UiExpr>,
}

impl<'a> ViewCompiler<'a> {
    fn fresh_uid(&mut self) -> usize {
        let id = self.next_uid;
        self.next_uid += 1;
        id
    }

    fn fresh_region_id(&mut self) -> usize {
        let id = self.next_region_fn_id;
        self.next_region_fn_id += 1;
        id
    }

    fn ensure_lens(&mut self, kind: LensKind, target_type: ModelType) -> u16 {
        if let Some(&id) = self.lens_map.get(&kind) {
            return id;
        }
        let id = self.lenses.len() as u16;
        self.lens_map.insert(kind.clone(), id);
        self.lenses.push(CompiledLens {
            lens_id: id,
            kind,
            target_type,
        });
        id
    }

    // ---- Static pre-validation across all reachable components (`PUI401`, `PUI5xx`, `PUI620`) ----

    fn validate_all_reachable_components(&mut self) {
        let root_cid = self.prog.app.as_ref().and_then(|a| match a.view_sym {
            ResolvedSymbol::Component(c) => Some(c),
            _ => None,
        });
        let comp_ids: Vec<usize> = self.prog.reachable_components.iter().copied().collect();
        for cid in comp_ids {
            let mod_id = self.prog.components[cid].module_id;
            let body = self.prog.components[cid].body.clone();
            let params = self.prog.components[cid].params.clone();
            let is_root = Some(cid) == root_cid;
            let mut local_vars = BTreeSet::new();
            let mut model_vars = BTreeSet::new();
            let mut prop_params = BTreeSet::new();
            for p in &params {
                if let Some(n) = p.ident_name() {
                    model_vars.insert(n.to_owned());
                    if !is_root {
                        prop_params.insert(n.to_owned());
                    }
                }
            }
            let mut local_consts = BTreeMap::new();
            self.prevalidate_stmts(
                mod_id,
                &body,
                &mut local_vars,
                &mut model_vars,
                &prop_params,
                &mut local_consts,
            );
        }
    }

    fn prevalidate_stmts(
        &mut self,
        mod_id: ModuleId,
        stmts: &[UiStmt],
        local_objs: &mut BTreeSet<String>,
        model_vars: &mut BTreeSet<String>,
        prop_params: &BTreeSet<String>,
        local_consts: &mut BTreeMap<String, UiExpr>,
    ) {
        for stmt in stmts {
            match stmt {
                UiStmt::Block(bs, _) => self.prevalidate_stmts(
                    mod_id,
                    bs,
                    local_objs,
                    model_vars,
                    prop_params,
                    local_consts,
                ),
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let Some(init) = &d.init {
                            let is_local_call = if let UiExpr::Call { callee, .. } =
                                init.peel_parens()
                            {
                                matches!(
                                    self.prog.resolve_member_symbol(mod_id, callee),
                                    Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Local))
                                )
                            } else {
                                false
                            };
                            if let UiBindingPattern::Ident(n, _) = &d.pattern {
                                if is_local_call {
                                    local_objs.insert(n.clone());
                                } else {
                                    let subst =
                                        substitute_local_consts_in_expr(init, local_consts, 0);
                                    local_consts.insert(n.clone(), subst);
                                }
                            }
                            self.prevalidate_expr(
                                mod_id,
                                init,
                                local_objs,
                                model_vars,
                                prop_params,
                                local_consts,
                            );
                        }
                    }
                }
                UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) => {
                    self.prevalidate_expr(
                        mod_id,
                        e,
                        local_objs,
                        model_vars,
                        prop_params,
                        local_consts,
                    );
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.prevalidate_expr(
                        mod_id,
                        cond,
                        local_objs,
                        model_vars,
                        prop_params,
                        local_consts,
                    );
                    self.prevalidate_stmts(
                        mod_id,
                        std::slice::from_ref(then_branch),
                        local_objs,
                        model_vars,
                        prop_params,
                        &mut local_consts.clone(),
                    );
                    if let Some(el) = else_branch {
                        self.prevalidate_stmts(
                            mod_id,
                            std::slice::from_ref(el),
                            local_objs,
                            model_vars,
                            prop_params,
                            &mut local_consts.clone(),
                        );
                    }
                }
                UiStmt::Switch { disc, cases, .. } => {
                    self.prevalidate_expr(
                        mod_id,
                        disc,
                        local_objs,
                        model_vars,
                        prop_params,
                        local_consts,
                    );
                    for c in cases {
                        if let Some(t) = &c.test {
                            self.prevalidate_expr(
                                mod_id,
                                t,
                                local_objs,
                                model_vars,
                                prop_params,
                                local_consts,
                            );
                        }
                        self.prevalidate_stmts(
                            mod_id,
                            &c.stmts,
                            local_objs,
                            model_vars,
                            prop_params,
                            &mut local_consts.clone(),
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn prevalidate_expr(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        local_objs: &BTreeSet<String>,
        model_vars: &BTreeSet<String>,
        prop_params: &BTreeSet<String>,
        local_consts: &BTreeMap<String, UiExpr>,
    ) {
        match expr.peel_parens() {
            UiExpr::Jsx(node) => {
                self.prevalidate_jsx(mod_id, node, local_objs, model_vars, prop_params, local_consts);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.prevalidate_expr(mod_id, cond, local_objs, model_vars, prop_params, local_consts);
                self.prevalidate_expr(mod_id, then_expr, local_objs, model_vars, prop_params, local_consts);
                self.prevalidate_expr(mod_id, else_expr, local_objs, model_vars, prop_params, local_consts);
            }
            UiExpr::Binary { left, right, .. } => {
                self.prevalidate_expr(mod_id, left, local_objs, model_vars, prop_params, local_consts);
                self.prevalidate_expr(mod_id, right, local_objs, model_vars, prop_params, local_consts);
            }
            UiExpr::Unary { expr: inner, .. } => {
                self.prevalidate_expr(mod_id, inner, local_objs, model_vars, prop_params, local_consts);
            }
            UiExpr::Call { callee, args, .. } => {
                self.prevalidate_expr(mod_id, callee, local_objs, model_vars, prop_params, local_consts);
                for a in args {
                    {
                        let (UiCallArg::Expr(ae) | UiCallArg::Spread(ae, _)) = a;
                        self.prevalidate_expr(mod_id, ae, local_objs, model_vars, prop_params, local_consts);
                    }
                }
            }
            UiExpr::Arrow { params, body, .. } => {
                let mut child_model = model_vars.clone();
                let mut child_consts = local_consts.clone();
                for p in params {
                    if let Some(n) = p.ident_name() {
                        child_model.insert(n.to_owned());
                        child_consts.remove(n);
                    }
                }
                match body {
                    UiArrowBody::Expr(e) => {
                        self.prevalidate_expr(
                            mod_id,
                            e,
                            local_objs,
                            &child_model,
                            prop_params,
                            &child_consts,
                        );
                    }
                    UiArrowBody::Block(bs) => {
                        let mut child_loc = local_objs.clone();
                        self.prevalidate_stmts(
                            mod_id,
                            bs,
                            &mut child_loc,
                            &mut child_model,
                            prop_params,
                            &mut child_consts,
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn prevalidate_jsx(
        &mut self,
        mod_id: ModuleId,
        node: &UiJsxNode,
        local_objs: &BTreeSet<String>,
        model_vars: &BTreeSet<String>,
        prop_params: &BTreeSet<String>,
        local_consts: &BTreeMap<String, UiExpr>,
    ) {
        let resolved_tag = node
            .tag
            .as_deref()
            .and_then(|t| self.resolve_jsx_tag_symbol(mod_id, t));

        // Capability check (`PUI620`) on `<Sprite>` and `<Surface>`
        if let Some(ResolvedSymbol::Intrinsic(ik)) = resolved_tag {
            let cap = match ik {
                IntrinsicKind::ElemSprite => Some(("Sprite", "ui.sprite")),
                IntrinsicKind::ElemSurface => Some(("Surface", "ui.surface")),
                _ => None,
            };
            if let Some((el_name, cap_name)) = cap {
                self.required_capabilities.insert(cap_name.to_owned());
                if let Some(allowed) = self.allowed_capabilities
                    && !allowed.contains(cap_name)
                {
                    let sp = self.prog.span_of(mod_id, node.span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI620",
                        sp,
                        format!(
                            "Element `<{el_name}>` requires host capability `{cap_name}`, which is not declared by the target."
                        ),
                        format!(
                            "Declare `{cap_name}` in the target host capabilities or replace `<{el_name}>` with `<View>` / `<Image>`."
                        ),
                    ));
                }
            }
        }

        let is_builtin_elem = matches!(
            resolved_tag,
            Some(ResolvedSymbol::Intrinsic(ik)) if ik.host_node_type().is_some()
        );

        for attr in &node.attrs {
            match attr {
                UiJsxAttr::Spread { span, .. } => {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI312",
                        sp,
                        "JSX attribute spread (`{...props}`) is not permitted in Perceus-UI because every prop binding and slot must be known statically.".to_owned(),
                        "Pass explicit named attributes instead of `{...props}`.".to_owned(),
                    ));
                }
                UiJsxAttr::Named {
                    name, value, span, ..
                } => {
                    if is_builtin_elem && (name == "class" || name == "className") {
                        match value {
                            UiJsxAttrValue::String(s, s_span) => {
                                self.styles
                                    .validate_and_intern(self.prog, mod_id, *s_span, s);
                            }
                            UiJsxAttrValue::Expr(e, e_span) => {
                                let subst_e =
                                    substitute_local_consts_in_expr(e, local_consts, 0);
                                if !expr_references_prop_params(&subst_e, prop_params)
                                    && let Some(branches) = enumerate_class_branches(
                                        self.prog, mod_id, &subst_e, *e_span,
                                    )
                                {
                                    for (_, cls) in branches {
                                        self.styles
                                            .validate_and_intern(self.prog, mod_id, *e_span, &cls);
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else if is_event_attr_name(name) {
                        if let UiJsxAttrValue::Expr(e, _) = value {
                            self.validate_handler_attr_expr(
                                mod_id, e, *span, local_objs, model_vars,
                            );
                        }
                    } else {
                        match value {
                            UiJsxAttrValue::Expr(e, _) => {
                                self.prevalidate_expr(
                                    mod_id,
                                    e,
                                    local_objs,
                                    model_vars,
                                    prop_params,
                                    local_consts,
                                );
                            }
                            UiJsxAttrValue::Jsx(jn) => {
                                self.prevalidate_jsx(
                                    mod_id,
                                    jn,
                                    local_objs,
                                    model_vars,
                                    prop_params,
                                    local_consts,
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        for ch in &node.children {
            match ch {
                UiJsxChild::Element(jn) => {
                    self.prevalidate_jsx(
                        mod_id,
                        jn,
                        local_objs,
                        model_vars,
                        prop_params,
                        local_consts,
                    );
                }
                UiJsxChild::Expr { expr, .. } => {
                    self.prevalidate_expr(
                        mod_id,
                        expr,
                        local_objs,
                        model_vars,
                        prop_params,
                        local_consts,
                    );
                }
                UiJsxChild::Text(_, _) => {}
            }
        }
    }

    fn validate_handler_attr_expr(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        _attr_span: Span,
        local_objs: &BTreeSet<String>,
        model_vars: &BTreeSet<String>,
    ) {
        match expr.peel_parens() {
            UiExpr::Arrow {
                is_async,
                params,
                body,
                span,
                ..
            } => {
                if *is_async {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "Event handler cannot be `async`.".to_owned(),
                        "Dispatch a synchronous `tx(...)` that issues `fx.request(...)` instead."
                            .to_owned(),
                    ));
                    return;
                }
                let mut h_scalars = BTreeSet::new();
                for p in params {
                    if let Some(n) = p.ident_name() {
                        h_scalars.insert(n.to_owned());
                    }
                }
                match body {
                    UiArrowBody::Expr(e) => {
                        self.validate_handler_expr(mod_id, e, local_objs, model_vars, &h_scalars);
                    }
                    UiArrowBody::Block(stmts) => {
                        self.validate_handler_stmts(
                            mod_id,
                            stmts,
                            local_objs,
                            model_vars,
                            &mut h_scalars,
                        );
                    }
                }
            }
            UiExpr::FnExpr { span, .. } => {
                let sp = self.prog.span_of(mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI401",
                    sp,
                    "`function` expression is not permitted as an event handler; use an arrow `() => ...` or a handler prop.".to_owned(),
                    "Replace `function(...) { ... }` with `(...) => { ... }`.".to_owned(),
                ));
            }
            // Identifier or `props.onRemove` forwarding a handler prop is valid!
            UiExpr::Ident(_, _) | UiExpr::Member { .. } => {}
            other => {
                let sp = self.prog.span_of(mod_id, other.span());
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI401",
                    sp,
                    "Event attribute must be an arrow handler `() => ...` or a handler prop reference.".to_owned(),
                    "Wrap the dispatch in an arrow function: `() => myTx(m)`.".to_owned(),
                ));
            }
        }
    }

    fn validate_handler_stmts(
        &mut self,
        mod_id: ModuleId,
        stmts: &[UiStmt],
        local_objs: &BTreeSet<String>,
        model_vars: &BTreeSet<String>,
        h_scalars: &mut BTreeSet<String>,
    ) {
        for st in stmts {
            match st {
                UiStmt::Empty(_) => {}
                UiStmt::Block(bs, _) => {
                    self.validate_handler_stmts(mod_id, bs, local_objs, model_vars, h_scalars);
                }
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let UiBindingPattern::Ident(n, _) = &d.pattern {
                            h_scalars.insert(n.clone());
                        }
                        if let Some(init) = &d.init {
                            self.validate_handler_expr(
                                mod_id, init, local_objs, model_vars, h_scalars,
                            );
                        }
                    }
                }
                UiStmt::Expr(e, _) => {
                    self.validate_handler_expr(mod_id, e, local_objs, model_vars, h_scalars);
                }
                UiStmt::Return(opt, _) => {
                    if let Some(e) = opt {
                        self.validate_handler_expr(mod_id, e, local_objs, model_vars, h_scalars);
                    }
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.validate_handler_expr(mod_id, cond, local_objs, model_vars, h_scalars);
                    self.validate_handler_stmts(
                        mod_id,
                        std::slice::from_ref(then_branch),
                        local_objs,
                        model_vars,
                        h_scalars,
                    );
                    if let Some(el) = else_branch {
                        self.validate_handler_stmts(
                            mod_id,
                            std::slice::from_ref(el),
                            local_objs,
                            model_vars,
                            h_scalars,
                        );
                    }
                }
                UiStmt::For { span, .. }
                | UiStmt::ForOf { span, .. }
                | UiStmt::ForIn { span, .. }
                | UiStmt::While { span, .. }
                | UiStmt::DoWhile { span, .. } => {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "Loops are not permitted inside an event handler body.".to_owned(),
                        "Move the loop into a `tx(...)` transaction and dispatch that transaction from the handler.".to_owned(),
                    ));
                }
                UiStmt::Try { span, .. } => {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "`try` / `catch` is not permitted inside an event handler body.".to_owned(),
                        "Validate inputs with `if` checks and dispatch a `tx(...)` transaction."
                            .to_owned(),
                    ));
                }
                UiStmt::Switch { span, .. } => {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "`switch` is not permitted inside an event handler body; use `if` / `else` or move branching into a `tx(...)`.".to_owned(),
                        "Rewrite as `if` / `else` or move the `switch` into a `tx(...)` transaction.".to_owned(),
                    ));
                }
                UiStmt::Throw(_, span) => {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "`throw` is not permitted inside an event handler body.".to_owned(),
                        "Return early or dispatch an error-reporting transaction.".to_owned(),
                    ));
                }
                UiStmt::Fn(f) => {
                    let sp = self.prog.span_of(mod_id, f.span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "Nested function declaration is not permitted inside an event handler."
                            .to_owned(),
                        "Hoist pure logic to a module-level function or `tx(...)`.".to_owned(),
                    ));
                }
                UiStmt::Break(_, span) | UiStmt::Continue(_, span) => {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "`break` / `continue` is not permitted inside an event handler.".to_owned(),
                        "Use `return;` for early exit.".to_owned(),
                    ));
                }
            }
        }
    }

    fn validate_handler_expr(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        local_objs: &BTreeSet<String>,
        model_vars: &BTreeSet<String>,
        h_scalars: &BTreeSet<String>,
    ) {
        match expr.peel_parens() {
            UiExpr::Arrow { span, .. } | UiExpr::FnExpr { span, .. } => {
                let sp = self.prog.span_of(mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI401",
                    sp,
                    "Nested closure is not permitted inside a hoisted event handler.".to_owned(),
                    "Hoist callbacks into a top-level `tx(...)`.".to_owned(),
                ));
            }
            UiExpr::Unary {
                op: UnaryOp::Await | UnaryOp::Delete,
                span,
                ..
            } => {
                let sp = self.prog.span_of(mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI401",
                    sp,
                    "Unsupported unary operator inside an event handler.".to_owned(),
                    "Move state updates into a `tx(...)` transaction.".to_owned(),
                ));
            }
            UiExpr::Assign {
                target,
                value,
                span,
                ..
            } => {
                let ok_target = match target.peel_parens() {
                    UiExpr::Ident(n, _) => h_scalars.contains(n),
                    UiExpr::Member { object, .. } => {
                        matches!(object.peel_parens(), UiExpr::Ident(n, _) if local_objs.contains(n))
                    }
                    _ => false,
                };
                if !ok_target {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "Event handler cannot directly mutate the model or non-local state.".to_owned(),
                        "Mutate `local({...})` fields or dispatch a `tx(...)` transaction to update the model.".to_owned(),
                    ));
                }
                self.validate_handler_expr(mod_id, value, local_objs, model_vars, h_scalars);
            }
            UiExpr::Update {
                expr: target, span, ..
            } => {
                let ok_target = match target.peel_parens() {
                    UiExpr::Ident(n, _) => h_scalars.contains(n),
                    UiExpr::Member { object, .. } => {
                        matches!(object.peel_parens(), UiExpr::Ident(n, _) if local_objs.contains(n))
                    }
                    _ => false,
                };
                if !ok_target {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        "Event handler cannot increment/decrement a model field directly."
                            .to_owned(),
                        "Dispatch a `tx(...)` transaction to update model state.".to_owned(),
                    ));
                }
            }
            UiExpr::Call {
                callee, args, span, ..
            } => {
                if let Some(impure_name) = is_impure_global_call(self.prog, mod_id, callee) {
                    let sp = self.prog.span_of(mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI401",
                        sp,
                        format!("Direct side effect `{impure_name}` is not permitted inside an event handler."),
                        "Dispatch a `tx(...)` transaction that triggers effects through `fx`.".to_owned(),
                    ));
                }
                let _ = model_vars;
                for a in args {
                    {
                        let (UiCallArg::Expr(ae) | UiCallArg::Spread(ae, _)) = a;
                        self.validate_handler_expr(mod_id, ae, local_objs, model_vars, h_scalars);
                    }
                }
            }
            UiExpr::Binary { left, right, .. } => {
                self.validate_handler_expr(mod_id, left, local_objs, model_vars, h_scalars);
                self.validate_handler_expr(mod_id, right, local_objs, model_vars, h_scalars);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.validate_handler_expr(mod_id, cond, local_objs, model_vars, h_scalars);
                self.validate_handler_expr(mod_id, then_expr, local_objs, model_vars, h_scalars);
                self.validate_handler_expr(mod_id, else_expr, local_objs, model_vars, h_scalars);
            }
            _ => {}
        }
    }

    fn resolve_jsx_tag_symbol(&self, mod_id: ModuleId, tag: &str) -> Option<ResolvedSymbol> {
        if let Some((ns, member)) = tag.split_once('.') {
            if let Some(ResolvedSymbol::Namespace(tmod)) = self.prog.resolve_value(mod_id, ns) {
                return self.prog.modules[tmod].value_exports.get(member).cloned();
            }
            return None;
        }
        self.prog.resolve_value(mod_id, tag)
    }

    // ---- Root View & Component Compilation ----

    fn compile_root_view_and_regions(&mut self) -> String {
        let Some(root_ty) = self.layout.root_type.clone() else {
            return "function __pui_view_entry(_m: any): void {}\n".to_owned();
        };
        let Some(app) = self.prog.app.clone() else {
            return "function __pui_view_entry(_m: any): void {}\n".to_owned();
        };
        let Some(ResolvedSymbol::Component(root_cid)) = Some(app.view_sym) else {
            return "function __pui_view_entry(_m: any): void {}\n".to_owned();
        };

        let root_ts = root_ty.ts_type_str(&self.layout.structs);
        let root_comp = self.prog.components[root_cid].clone();
        let root_param_name = root_comp
            .params
            .first()
            .and_then(UiParam::ident_name)
            .unwrap_or("m")
            .to_owned();

        let mut env = BTreeMap::new();
        env.insert(
            root_param_name.clone(),
            ViewBinding::RootSlice {
                expr_ts: "m".to_owned(),
                chain: Vec::new(),
                ty: root_ty.clone(),
            },
        );
        // Also support `props.m` or direct root parameter when root component takes `(m: Focus<Model>)`
        let mut slots = SlotCounter::default();
        let norm = normalize_component_body(&root_comp.body);

        let mut mount_body = String::new();
        let mut patch_body = String::new();
        self.compile_normalized_body(
            root_comp.module_id,
            root_cid,
            &norm,
            &mut env,
            &mut slots,
            "__root_inst",
            "1",
            "0",
            0, // domain 0
            &mut mount_body,
            &mut patch_body,
            4,
        );

        let subtree_words = self
            .dirty
            .component_root_subtree_masks
            .get(root_cid)
            .map_or_else(|| vec![1], |m| m.words.clone());
        self.component_reports.push(ComponentSlotReport {
            name: root_comp.local_name.clone(),
            node_slots: slots.node_slots,
            num_slots: slots.num_slots,
            cap_num_slots: slots.cap_num_slots,
            cap_str_slots: slots.cap_str_slots,
            loc_num_slots: slots.loc_num_slots,
            loc_str_slots: slots.loc_str_slots,
            subtree_dirty_words: subtree_words,
        });

        let root_wc = self.dirty.domains[0].word_count;
        let mut load_dirty = String::new();
        for w in 0..root_wc {
            load_dirty.push_str(&format!("  const __d{w} = __PUI_DIRTY[{w}];\n"));
        }

        let sub_gate = if app.subscriptions_sym.is_some() {
            let sub_test = if self.dirty.subscription_mask.is_zero() {
                "!__pui_subs_mounted".to_owned()
            } else {
                format!(
                    "!__pui_subs_mounted || {}",
                    self.dirty.subscription_mask.ts_test_expr("__d")
                )
            };
            format!("  if ({sub_test}) {{ __pui_reconcile_subs(m); __pui_subs_mounted = true; }}\n")
        } else {
            String::new()
        };

        let flush_cmd_buf = if self.host_encoding == HostEncoding::CommandBuffer {
            "  __pui_flushCmdBuf();\n"
        } else {
            ""
        };

        let mut out = String::new();
        out.push_str("let __root_inst = 0;\nlet __pui_subs_mounted = false;\n");
        out.push_str(&format!(
            "function __pui_view_mount(m: {root_ts}): void {{\n  if (m === null) return;\n  __root_inst = __pui_allocInst({}, {}, {}, {}, {}, {});\n  const __nb = __PUI_INST_NB[__root_inst];\n  const __qb = __PUI_INST_QB[__root_inst];\n{mount_body}}}\nfunction __pui_view_patch(m: {root_ts}): void {{\n  if (m === null) return;\n{load_dirty}  const __nb = __PUI_INST_NB[__root_inst];\n  const __qb = __PUI_INST_QB[__root_inst];\n{patch_body}}}\nfunction __pui_view_entry(m: {root_ts}): void {{\n  if (m === null) return;\n{load_dirty}  if (__root_inst === 0) {{\n    __pui_view_mount(m);\n  }} else {{\n    __pui_view_patch(m);\n  }}\n{sub_gate}  __pui_clearDirty();\n  __pui_view_pass++;\n{flush_cmd_buf}}}\n",
            slots.node_slots,
            slots.num_slots,
            slots.cap_num_slots,
            slots.cap_str_slots,
            slots.loc_num_slots,
            slots.loc_str_slots,
        ));

        if root_ty.is_non_scalar_heap() {
            for fn_name in ["__pui_view_mount", "__pui_view_patch", "__pui_view_entry"] {
                self.ownership_obligations.push((
                    fn_name.to_owned(),
                    root_comp.module_id,
                    root_comp.span,
                    false,
                ));
            }
        }

        out
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn compile_normalized_body(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        norm: &NormalizedViewBody,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        match norm {
            NormalizedViewBody::WithPrelude { stmts, inner } => {
                for st in stmts {
                    self.emit_view_prelude_stmt(
                        mod_id, env, slots, inst_var, st, mount_out, patch_out, indent,
                    );
                }
                self.compile_normalized_body(
                    mod_id,
                    owner_comp,
                    inner,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            NormalizedViewBody::Leaf(None) => {}
            NormalizedViewBody::Leaf(Some(expr)) => {
                self.compile_view_return_expr(
                    mod_id,
                    owner_comp,
                    expr,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            NormalizedViewBody::BranchIf {
                cond,
                then_body,
                else_body,
            } => {
                self.compile_multi_branch_region(
                    mod_id,
                    owner_comp,
                    &[
                        (Some(cond.clone()), (**then_body).clone()),
                        (None, (**else_body).clone()),
                    ],
                    false,
                    None,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            NormalizedViewBody::BranchSwitch { disc, arms } => {
                // Convert `switch (disc) { case t_i: ... }` into `disc === t_i` conditional arms
                let mut cond_arms = Vec::with_capacity(arms.len());
                for (test_opt, arm_body) in arms {
                    let cond_opt = test_opt.as_ref().map(|t| UiExpr::Binary {
                        op: BinaryOp::StrictEq,
                        left: Box::new(disc.clone()),
                        right: Box::new(t.clone()),
                        span: t.span(),
                    });
                    cond_arms.push((cond_opt, arm_body.clone()));
                }
                let _ = pad;
                self.compile_multi_branch_region(
                    mod_id,
                    owner_comp,
                    &cond_arms,
                    false,
                    None,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_view_prelude_stmt(
        &mut self,
        mod_id: ModuleId,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        stmt: &UiStmt,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let UiStmt::Var { decls, .. } = stmt else {
            return;
        };
        for d in decls {
            let Some(init) = &d.init else {
                continue;
            };
            // 1. `const ui = local({ open: false, query: "" })`
            if let UiExpr::Call { callee, args, .. } = init.peel_parens()
                && matches!(
                    self.prog.resolve_member_symbol(mod_id, callee),
                    Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Local))
                )
            {
                if let UiBindingPattern::Ident(var_name, _) = &d.pattern
                    && let Some(UiCallArg::Expr(arg0)) = args.first()
                    && let UiExpr::Object(props, _) = arg0.peel_parens()
                {
                    let mut fields = BTreeMap::new();
                    for p in props {
                        if let UiObjProp::KeyVal { key, value, .. } = p {
                            let mut mp = String::new();
                            let val_ts = self.emit_view_expr(mod_id, env, value, &mut mp, indent);
                            mount_out.push_str(&mp);
                            match classify_local_init_kind(value) {
                                LocalFieldKind::String => {
                                    let lslot = slots.loc_str_slots;
                                    slots.loc_str_slots += 1;
                                    mount_out.push_str(&format!(
                                        "{pad}__PUI_LOC_STR[__PUI_INST_LSB[{inst_var}] + {lslot}] = {val_ts};\n"
                                    ));
                                    fields.insert(key.clone(), (lslot, LocalFieldKind::String));
                                }
                                LocalFieldKind::Boolean => {
                                    let lslot = slots.loc_num_slots;
                                    slots.loc_num_slots += 1;
                                    mount_out.push_str(&format!(
                                        "{pad}__PUI_LOC_NUM[__PUI_INST_LNB[{inst_var}] + {lslot}] = ({val_ts}) ? 1 : 0;\n"
                                    ));
                                    fields.insert(key.clone(), (lslot, LocalFieldKind::Boolean));
                                }
                                LocalFieldKind::Number => {
                                    let lslot = slots.loc_num_slots;
                                    slots.loc_num_slots += 1;
                                    mount_out.push_str(&format!(
                                        "{pad}__PUI_LOC_NUM[__PUI_INST_LNB[{inst_var}] + {lslot}] = +({val_ts});\n"
                                    ));
                                    fields.insert(key.clone(), (lslot, LocalFieldKind::Number));
                                }
                            }
                        }
                    }
                    env.insert(
                        var_name.clone(),
                        ViewBinding::LocalObj {
                            inst_var: inst_var.to_owned(),
                            fields,
                        },
                    );
                }
                continue;
            }

            // 2. `const { m, route } = props` destructuring of a `PropsObject` or `RootSlice`!
            if let UiBindingPattern::Object(pat_props, _) = &d.pattern {
                if let UiExpr::Ident(src_name, _) = init.peel_parens()
                    && let Some(src_b) = env.get(src_name).cloned()
                {
                    match src_b {
                        ViewBinding::PropsObject(pmap) => {
                            for pp in pat_props {
                                if let UiBindingPattern::Ident(local_n, _) = &pp.target
                                    && let Some(vb) = pmap.get(&pp.key)
                                {
                                    env.insert(local_n.clone(), vb.clone());
                                }
                            }
                            continue;
                        }
                        ViewBinding::RootSlice { expr_ts, chain, ty } => {
                            for pp in pat_props {
                                if let UiBindingPattern::Ident(local_n, _) = &pp.target
                                    && let Some(fty) =
                                        self.layout.resolve_single_field(&ty, &pp.key)
                                {
                                    let mut fchain = chain.clone();
                                    fchain.push(pp.key.clone());
                                    env.insert(
                                        local_n.clone(),
                                        ViewBinding::RootSlice {
                                            expr_ts: format!("{expr_ts}.{}", pp.key),
                                            chain: fchain,
                                            ty: fty,
                                        },
                                    );
                                }
                            }
                            continue;
                        }
                        _ => {}
                    }
                }
                continue;
            }

            // 3. `const sub = m.subSlice`, `const found = m.items.find(...)`, or `const left = count(m.items, ...)`
            if let UiBindingPattern::Ident(var_name, _) = &d.pattern {
                if let Some(slice_b) = self.try_resolve_slice_binding(mod_id, env, init) {
                    env.insert(var_name.clone(), slice_b);
                    continue;
                }
                if let UiExpr::Call { callee, args, .. } = init.peel_parens()
                    && let UiExpr::Member {
                        object: arr_obj,
                        prop,
                        optional: false,
                        ..
                    } = callee.peel_parens()
                    && prop == "find"
                    && let Some(UiCallArg::Expr(pred_arrow)) = args.first()
                    && let Some(ViewBinding::RootSlice {
                        expr_ts: arr_ts,
                        chain: arr_chain,
                        ty: ModelType::Array(elem_ty),
                    }) = self.try_resolve_slice_binding(mod_id, env, arr_obj)
                    && elem_ty.is_non_scalar_heap()
                {
                    let uid = self.fresh_uid();
                    let fidx = format!("__fidx_{uid}");
                    let ivar = format!("__fi_{uid}");
                    let item_expr = format!("{arr_ts}[{ivar}]");
                    let pred_m = self.inline_arrow_body_in_view(
                        mod_id,
                        env,
                        pred_arrow,
                        &item_expr,
                        &ivar,
                        &elem_ty,
                    );
                    let pred_p = self.inline_arrow_body_in_view(
                        mod_id,
                        env,
                        pred_arrow,
                        &item_expr,
                        &ivar,
                        &elem_ty,
                    );
                    mount_out.push_str(&format!(
                        "{pad}let {fidx} = -1;\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({pred_m}) {{ {fidx} = {ivar}; break; }} }}\n"
                    ));
                    patch_out.push_str(&format!(
                        "{pad}let {fidx} = -1;\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({pred_p}) {{ {fidx} = {ivar}; break; }} }}\n"
                    ));
                    let (key_field, dirty_list_slot) = self
                        .lenses
                        .iter()
                        .find_map(|l| match &l.kind {
                            LensKind::ArrayRow {
                                array_path,
                                key_field,
                                dirty_list_slot,
                                ..
                            } if array_path == &arr_chain && key_field.is_some() => {
                                Some((key_field.clone(), *dirty_list_slot))
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| {
                            let slot = self.dirty_list_slots.get(&arr_chain).copied().unwrap_or(0);
                            (None, slot)
                        });
                    env.insert(
                        var_name.clone(),
                        ViewBinding::FoundArrayRow {
                            arr_ts,
                            arr_chain,
                            idx_var: fidx,
                            ty: *elem_ty,
                            key_field,
                            dirty_list_slot,
                        },
                    );
                    continue;
                }
                let uid = self.fresh_uid();
                let tmp = format!("__vl_{}_{uid}", sanitize_ident(var_name));
                let mut mp = String::new();
                let val_m = self.emit_view_expr(mod_id, env, init, &mut mp, indent);
                mount_out.push_str(&mp);
                mount_out.push_str(&format!("{pad}const {tmp} = {val_m};\n"));

                let mut pp = String::new();
                let val_p = self.emit_view_expr(mod_id, env, init, &mut pp, indent);
                patch_out.push_str(&pp);
                patch_out.push_str(&format!("{pad}const {tmp} = {val_p};\n"));

                let is_str = self.infer_expr_is_string(mod_id, env, init);
                let subst_init =
                    substitute_view_class_ast(self.prog, mod_id, init, env, &self.scalar_ast_by_ts, 0);
                self.scalar_ast_by_ts.insert(tmp.clone(), subst_init);
                env.insert(
                    var_name.clone(),
                    ViewBinding::ScalarExpr {
                        expr_ts: tmp,
                        is_string: is_str,
                    },
                );
            }
        }
    }

    fn try_resolve_slice_binding(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
    ) -> Option<ViewBinding> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => match env.get(n)? {
                b @ (ViewBinding::RootSlice { .. }
                | ViewBinding::RowSlice { .. }
                | ViewBinding::HandlerProp { .. }
                | ViewBinding::SlotProp(_)) => Some(b.clone()),
                _ => None,
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && let Some(ViewBinding::PropsObject(pmap)) = env.get(obj_n)
                {
                    return pmap.get(prop).cloned();
                }
                let base = self.try_resolve_slice_binding(mod_id, env, object)?;
                if let ViewBinding::RootSlice {
                    expr_ts,
                    mut chain,
                    ty,
                } = base
                {
                    let fty = self.layout.resolve_single_field(&ty, prop)?;
                    if fty.is_non_scalar_heap() {
                        chain.push(prop.clone());
                        return Some(ViewBinding::RootSlice {
                            expr_ts: format!("{expr_ts}.{prop}"),
                            chain,
                            ty: fty,
                        });
                    }
                }
                None
            }
            UiExpr::Index {
                object,
                index,
                optional: false,
                ..
            } => {
                let base = self.try_resolve_slice_binding(mod_id, env, object)?;
                if let ViewBinding::RootSlice {
                    expr_ts,
                    chain,
                    ty: ModelType::Array(elem),
                } = base
                    && elem.is_non_scalar_heap()
                {
                    let mut pre = String::new();
                    let idx_ts = self.emit_view_expr(mod_id, env, index, &mut pre, 0);
                    if pre.is_empty() {
                        return Some(ViewBinding::RootSlice {
                            expr_ts: format!("{expr_ts}[{idx_ts}]"),
                            chain,
                            ty: *elem,
                        });
                    }
                }
                None
            }
            // `top(props.nav)` / `currentTab(props.tabs)` returning `Focus<Route>`!
            UiExpr::Call { callee, args, .. } => {
                if let Some(ResolvedSymbol::Helper(hid)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    let hname = self.prog.helpers[hid].local_name.clone();
                    if matches!(hname.as_str(), "top" | "currentTab")
                        && let Some(UiCallArg::Expr(arg0)) = args.first()
                        && let Some(ViewBinding::RootSlice {
                            expr_ts,
                            mut chain,
                            ty,
                        }) = self.try_resolve_slice_binding(mod_id, env, arg0)
                    {
                        let field = if hname == "top" { "stack" } else { "items" };
                        if let Some(ModelType::Array(elem)) =
                            self.layout.resolve_single_field(&ty, field)
                        {
                            chain.push(field.to_owned());
                            let call_ts = if hname == "top" {
                                format!("{expr_ts}.stack[{expr_ts}.stack.length - 1]")
                            } else {
                                format!("{expr_ts}.items[{expr_ts}.active]")
                            };
                            return Some(ViewBinding::RootSlice {
                                expr_ts: call_ts,
                                chain,
                                ty: *elem,
                            });
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_view_return_expr(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        expr: &UiExpr,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        match expr.peel_parens() {
            UiExpr::Null(_) | UiExpr::Undefined(_) | UiExpr::Bool(false, _) => {}
            UiExpr::Jsx(node) => {
                self.compile_jsx_node(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                let folded_cond = substitute_view_class_ast(
                    self.prog,
                    mod_id,
                    cond,
                    env,
                    &self.scalar_ast_by_ts,
                    0,
                );
                if let Some(known) = eval_static_truthiness(&folded_cond) {
                    let chosen = if known { then_expr } else { else_expr };
                    self.compile_view_return_expr(
                        mod_id,
                        owner_comp,
                        chosen,
                        env,
                        slots,
                        inst_var,
                        parent_expr,
                        anchor_expr,
                        domain_id,
                        mount_out,
                        patch_out,
                        indent,
                    );
                    return;
                }
                self.compile_multi_branch_region(
                    mod_id,
                    owner_comp,
                    &[
                        (
                            Some((**cond).clone()),
                            NormalizedViewBody::Leaf(Some((**then_expr).clone())),
                        ),
                        (None, NormalizedViewBody::Leaf(Some((**else_expr).clone()))),
                    ],
                    false,
                    None,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            UiExpr::Binary {
                op: BinaryOp::And,
                left,
                right,
                ..
            } => {
                let folded_left = substitute_view_class_ast(
                    self.prog,
                    mod_id,
                    left,
                    env,
                    &self.scalar_ast_by_ts,
                    0,
                );
                if let Some(known) = eval_static_truthiness(&folded_left) {
                    if known {
                        self.compile_view_return_expr(
                            mod_id,
                            owner_comp,
                            right,
                            env,
                            slots,
                            inst_var,
                            parent_expr,
                            anchor_expr,
                            domain_id,
                            mount_out,
                            patch_out,
                            indent,
                        );
                    }
                    return;
                }
                self.compile_multi_branch_region(
                    mod_id,
                    owner_comp,
                    &[
                        (
                            Some((**left).clone()),
                            NormalizedViewBody::Leaf(Some((**right).clone())),
                        ),
                        (None, NormalizedViewBody::Leaf(None)),
                    ],
                    false,
                    None,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            other => {
                // Compile-time unrolling of `STATIC_CONST_ARRAY.map((el, idx) => <JSX />)`!
                if let UiExpr::Call {
                    callee, args, span, ..
                } = other
                    && let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && prop == "map"
                    && let Some(UiCallArg::Expr(arrow)) = args.first()
                    && let UiExpr::Arrow { params, body, .. } = arrow.peel_parens()
                    && let Some((arr_ts, elems)) = resolve_static_const_array(
                        self.prog,
                        mod_id,
                        object,
                        env,
                        &self.scalar_ast_by_ts,
                    )
                {
                    let el_param = params.first().and_then(UiParam::ident_name);
                    let idx_param = params.get(1).and_then(UiParam::ident_name);
                    for (k, elem) in elems.iter().enumerate() {
                        let crate::engine::compiler::ui::ast::UiArrayElem::Expr(item_e) = elem
                        else {
                            continue;
                        };
                        let mut iter_env = env.clone();
                        if let Some(en) = el_param {
                            if let UiExpr::Object(obj_props, _) = peel_const_table_expr(item_e) {
                                let mut sub_props = BTreeMap::new();
                                for op in obj_props {
                                    if let UiObjProp::KeyVal { key, value, .. } = op {
                                        let pv = peel_const_table_expr(value);
                                        let (ets, is_str) = match pv {
                                            UiExpr::String(s, sp) => {
                                                let q = quote_js_str(s);
                                                self.scalar_ast_by_ts
                                                    .insert(q.clone(), UiExpr::String(s.clone(), *sp));
                                                (q, true)
                                            }
                                            UiExpr::Number(n, raw, sp) => {
                                                self.scalar_ast_by_ts.insert(
                                                    raw.clone(),
                                                    UiExpr::Number(*n, raw.clone(), *sp),
                                                );
                                                (raw.clone(), false)
                                            }
                                            UiExpr::Bool(b, sp) => {
                                                let bs =
                                                    if *b { "true" } else { "false" }.to_owned();
                                                self.scalar_ast_by_ts
                                                    .insert(bs.clone(), UiExpr::Bool(*b, *sp));
                                                (bs, false)
                                            }
                                            _ => (format!("{arr_ts}[{k}].{key}"), false),
                                        };
                                        sub_props.insert(
                                            key.clone(),
                                            ViewBinding::ScalarExpr {
                                                expr_ts: ets,
                                                is_string: is_str,
                                            },
                                        );
                                    }
                                }
                                iter_env.insert(en.to_owned(), ViewBinding::PropsObject(sub_props));
                            } else {
                                let ets = format!("{arr_ts}[{k}]");
                                let is_str =
                                    matches!(peel_const_table_expr(item_e), UiExpr::String(..));
                                self.scalar_ast_by_ts
                                    .insert(ets.clone(), peel_const_table_expr(item_e).clone());
                                iter_env.insert(
                                    en.to_owned(),
                                    ViewBinding::ScalarExpr {
                                        expr_ts: ets,
                                        is_string: is_str,
                                    },
                                );
                            }
                        }
                        if let Some(inm) = idx_param {
                            let ks = k.to_string();
                            self.scalar_ast_by_ts
                                .insert(ks.clone(), UiExpr::Number(k as f64, ks.clone(), *span));
                            iter_env.insert(
                                inm.to_owned(),
                                ViewBinding::ScalarExpr {
                                    expr_ts: ks,
                                    is_string: false,
                                },
                            );
                        }
                        match body {
                            UiArrowBody::Expr(be) => {
                                self.compile_view_return_expr(
                                    mod_id,
                                    owner_comp,
                                    be,
                                    &mut iter_env,
                                    slots,
                                    inst_var,
                                    parent_expr,
                                    anchor_expr,
                                    domain_id,
                                    mount_out,
                                    patch_out,
                                    indent,
                                );
                            }
                            UiArrowBody::Block(bs) => {
                                let norm = normalize_component_body(bs);
                                self.compile_normalized_body(
                                    mod_id,
                                    owner_comp,
                                    &norm,
                                    &mut iter_env,
                                    slots,
                                    inst_var,
                                    parent_expr,
                                    anchor_expr,
                                    domain_id,
                                    mount_out,
                                    patch_out,
                                    indent,
                                );
                            }
                        }
                    }
                    return;
                }

                // Parameterized slot call (`{props.children(route)}`), plain slot (`{props.children}`), or scalar text!
                if let UiExpr::Call { callee, args, .. } = other
                    && let Some(slot_payload) = self.try_resolve_slot_expr(env, callee)
                {
                    let mut slot_args = Vec::with_capacity(args.len());
                    for a in args {
                        if let UiCallArg::Expr(ae) = a {
                            if let Some(sb) = self.try_resolve_slice_binding(mod_id, env, ae) {
                                slot_args.push(sb);
                            } else {
                                let mut mp = String::new();
                                let vts = self.emit_view_expr(mod_id, env, ae, &mut mp, indent);
                                mount_out.push_str(&mp);
                                patch_out.push_str(&mp);
                                let is_str = self.infer_expr_is_string(mod_id, env, ae);
                                let subst_ae = substitute_view_class_ast(
                                    self.prog,
                                    mod_id,
                                    ae,
                                    env,
                                    &self.scalar_ast_by_ts,
                                    0,
                                );
                                self.scalar_ast_by_ts.insert(vts.clone(), subst_ae);
                                slot_args.push(ViewBinding::ScalarExpr {
                                    expr_ts: vts,
                                    is_string: is_str,
                                });
                            }
                        }
                    }
                    self.compile_inlined_slot(
                        owner_comp,
                        &slot_payload,
                        &slot_args,
                        slots,
                        inst_var,
                        parent_expr,
                        anchor_expr,
                        domain_id,
                        mount_out,
                        patch_out,
                        indent,
                    );
                } else if let Some(slot_payload) = self.try_resolve_slot_expr(env, other) {
                    self.compile_inlined_slot(
                        owner_comp,
                        &slot_payload,
                        &[],
                        slots,
                        inst_var,
                        parent_expr,
                        anchor_expr,
                        domain_id,
                        mount_out,
                        patch_out,
                        indent,
                    );
                } else if is_missing_prop_expr(env, other) {
                    // Omitted optional prop/slot (`{props.children}`, `{props.headerRight}`, etc.) renders nothing.
                } else {
                    self.compile_dynamic_text_leaf(
                        mod_id,
                        other,
                        env,
                        slots,
                        parent_expr,
                        anchor_expr,
                        domain_id,
                        mount_out,
                        patch_out,
                        indent,
                    );
                }
            }
        }
    }

    fn try_resolve_slot_expr(
        &self,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
    ) -> Option<InlineSlotPayload> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => match env.get(n)? {
                ViewBinding::SlotProp(sp) => Some((**sp).clone()),
                _ => None,
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(ViewBinding::PropsObject(pmap)) = env.get(on)
                    && let Some(ViewBinding::SlotProp(sp)) = pmap.get(prop)
                {
                    return Some((**sp).clone());
                }
                None
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn compile_jsx_node(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        // Fragment `<>...</>`
        let Some(tag_name) = node.tag.as_deref() else {
            self.compile_jsx_children_sequence(
                mod_id,
                owner_comp,
                &node.children,
                env,
                slots,
                inst_var,
                parent_expr,
                anchor_expr,
                domain_id,
                mount_out,
                patch_out,
                indent,
            );
            return;
        };

        let resolved = self.resolve_jsx_tag_symbol(mod_id, tag_name);
        match resolved {
            Some(ResolvedSymbol::Intrinsic(ik)) if ik.host_node_type().is_some() => {
                self.compile_host_element(
                    mod_id,
                    owner_comp,
                    ik,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionShow)) => {
                self.compile_show_region(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionSwitch)) => {
                self.compile_switch_region(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionFor)) => {
                self.compile_for_region(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionIndex)) => {
                self.compile_index_region(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionVirtualList)) => {
                self.compile_virtual_list_region(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionPortal)) => {
                // `<Portal>` mounts under root `1` (`anchor = 0`)!
                self.compile_jsx_children_sequence(
                    mod_id,
                    owner_comp,
                    &node.children,
                    env,
                    slots,
                    inst_var,
                    "1",
                    "0",
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionDefer)) => {
                self.compile_defer_region(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionErrorBoundary)) => {
                self.compile_error_boundary_region(
                    mod_id,
                    owner_comp,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            Some(ResolvedSymbol::Component(child_cid)) => {
                self.compile_child_component_invocation(
                    mod_id,
                    child_cid,
                    node,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn compile_host_element(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        kind: IntrinsicKind,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let host_type = kind.host_node_type().unwrap_or(0);
        let nslot = slots.alloc_node();
        let uid = self.fresh_uid();
        let nvar = format!("__el_{uid}");

        mount_out.push_str(&format!(
            "{pad}const {nvar} = __pui_create({host_type});\n{pad}__PUI_NODES[__nb + {nslot}] = {nvar};\n"
        ));
        patch_out.push_str(&format!(
            "{pad}const {nvar} = __PUI_NODES[__nb + {nslot}];\n"
        ));

        // 1. Attributes (`class`, `style`, `src`, `value`, `focusable`, event handlers)
        for attr in &node.attrs {
            let UiJsxAttr::Named { name, value, .. } = attr else {
                continue;
            };
            if name == "class" || name == "className" {
                match value {
                    UiJsxAttrValue::String(s, s_span) => {
                        let sid = self
                            .styles
                            .validate_and_intern(self.prog, mod_id, *s_span, s);
                        if sid >= 0 {
                            mount_out.push_str(&format!("{pad}__pui_style({nvar}, {sid});\n"));
                        }
                    }
                    UiJsxAttrValue::Expr(e, e_span) => {
                        let subst_e = substitute_view_class_ast(
                            self.prog,
                            mod_id,
                            e,
                            env,
                            &self.scalar_ast_by_ts,
                            0,
                        );
                        if let Some(branches) =
                            enumerate_class_branches(self.prog, mod_id, &subst_e, *e_span)
                        {
                            let qslot = slots.alloc_num();
                            let mut pairs = Vec::with_capacity(branches.len());
                            for (conds, cls) in branches {
                                let sid = self
                                    .styles
                                    .validate_and_intern(self.prog, mod_id, *e_span, &cls);
                                pairs.push((conds, sid));
                            }
                            let (mp, style_expr_m) =
                                self.emit_class_branch_select(mod_id, env, &pairs, indent);
                            mount_out.push_str(&mp);
                            mount_out.push_str(&format!(
                                "{pad}{{ const __sv = {style_expr_m}; __PUI_NUMS[__qb + {qslot}] = __sv; if (__sv >= 0) __pui_style({nvar}, __sv); }}\n"
                            ));

                            let (pp, style_expr_p) =
                                self.emit_class_branch_select(mod_id, env, &pairs, indent + 2);
                            let mask_gate =
                                self.dirty_gate_for_expr(mod_id, env, &subst_e, domain_id);
                            patch_out.push_str(&format!(
                                "{pad}if ({mask_gate}) {{\n{pp}{pad}  const __sv = {style_expr_p};\n{pad}  if (__PUI_NUMS[__qb + {qslot}] !== __sv) {{ __PUI_NUMS[__qb + {qslot}] = __sv; __pui_style({nvar}, __sv); }}\n{pad}}}\n"
                            ));
                        }
                    }
                    _ => {}
                }
            } else if name == "style" {
                if let UiJsxAttrValue::Expr(e, _) = value
                    && let UiExpr::Object(props, _) = e.peel_parens()
                {
                    for p in props {
                        if let UiObjProp::KeyVal {
                            key, value: pval, ..
                        } = p
                            && let Some(pid) = host_style_prop_id(key)
                        {
                            if let Some(const_num) = try_static_number_or_color(pval) {
                                mount_out.push_str(&format!(
                                    "{pad}__pui_prop({nvar}, {pid}, {const_num});\n"
                                ));
                            } else {
                                let qslot = slots.alloc_num();
                                let mut mp = String::new();
                                let vm = self.emit_view_expr(mod_id, env, pval, &mut mp, indent);
                                mount_out.push_str(&mp);
                                mount_out.push_str(&format!(
                                    "{pad}{{ const __pv = +({vm}); __PUI_NUMS[__qb + {qslot}] = __pv; __pui_prop({nvar}, {pid}, __pv); }}\n"
                                ));
                                let mask_gate =
                                    self.dirty_gate_for_expr(mod_id, env, pval, domain_id);
                                let mut pp = String::new();
                                let vp =
                                    self.emit_view_expr(mod_id, env, pval, &mut pp, indent + 2);
                                patch_out.push_str(&format!(
                                    "{pad}if ({mask_gate}) {{\n{pp}{pad}  const __pv = +({vp});\n{pad}  if (__PUI_NUMS[__qb + {qslot}] !== __pv) {{ __PUI_NUMS[__qb + {qslot}] = __pv; __pui_prop({nvar}, {pid}, __pv); }}\n{pad}}}\n"
                                ));
                            }
                        }
                    }
                }
            } else if name == "src"
                && matches!(kind, IntrinsicKind::ElemImage | IntrinsicKind::ElemSprite)
            {
                match value {
                    UiJsxAttrValue::String(s, _) => {
                        let tex_id = self.styles.intern_image_resource(s);
                        mount_out.push_str(&format!("{pad}__pui_image({nvar}, {tex_id});\n"));
                    }
                    UiJsxAttrValue::Expr(e, _) => {
                        let qslot = slots.alloc_num();
                        let mut mp = String::new();
                        let vm = self.emit_image_expr(mod_id, env, e, &mut mp, indent);
                        mount_out.push_str(&mp);
                        mount_out.push_str(&format!(
                            "{pad}{{ const __iv = {vm}; __PUI_NUMS[__qb + {qslot}] = __iv; __pui_image({nvar}, __iv); }}\n"
                        ));
                        let mask_gate = self.dirty_gate_for_expr(mod_id, env, e, domain_id);
                        let mut pp = String::new();
                        let vp = self.emit_image_expr(mod_id, env, e, &mut pp, indent + 2);
                        patch_out.push_str(&format!(
                            "{pad}if ({mask_gate}) {{\n{pp}{pad}  const __iv = {vp};\n{pad}  if (__PUI_NUMS[__qb + {qslot}] !== __iv) {{ __PUI_NUMS[__qb + {qslot}] = __iv; __pui_image({nvar}, __iv); }}\n{pad}}}\n"
                        ));
                    }
                    _ => {}
                }
            } else if name == "value" && kind == IntrinsicKind::ElemTextInput {
                match value {
                    UiJsxAttrValue::String(s, _) => {
                        mount_out
                            .push_str(&format!("{pad}__pui_text({nvar}, {});\n", quote_js_str(s)));
                    }
                    UiJsxAttrValue::Expr(e, _) => {
                        let mut mp = String::new();
                        let vm = self.emit_view_expr(mod_id, env, e, &mut mp, indent);
                        mount_out.push_str(&mp);
                        mount_out.push_str(&format!("{pad}__pui_text({nvar}, \"\" + ({vm}));\n"));
                        let mask_gate = self.dirty_gate_for_expr(mod_id, env, e, domain_id);
                        let mut pp = String::new();
                        let vp = self.emit_view_expr(mod_id, env, e, &mut pp, indent + 2);
                        patch_out.push_str(&format!(
                            "{pad}if ({mask_gate}) {{\n{pp}{pad}  __pui_text({nvar}, \"\" + ({vp}));\n{pad}}}\n"
                        ));
                    }
                    _ => {}
                }
            } else if name == "focusable" {
                match value {
                    UiJsxAttrValue::BoolShorthand => {
                        mount_out.push_str(&format!(
                            "{pad}__pui_prop({nvar}, 32, 1);\n{pad}__pui_regFocusable({nvar}, 1);\n"
                        ));
                    }
                    UiJsxAttrValue::Expr(e, _) => {
                        let qslot = slots.alloc_num();
                        let mut mp = String::new();
                        let vm = self.emit_view_expr(mod_id, env, e, &mut mp, indent);
                        mount_out.push_str(&mp);
                        mount_out.push_str(&format!(
                            "{pad}{{ const __fv = ({vm}) ? 1 : 0; __PUI_NUMS[__qb + {qslot}] = __fv; __pui_prop({nvar}, 32, __fv); __pui_regFocusable({nvar}, __fv); }}\n"
                        ));
                        let mask_gate = self.dirty_gate_for_expr(mod_id, env, e, domain_id);
                        let mut pp = String::new();
                        let vp = self.emit_view_expr(mod_id, env, e, &mut pp, indent + 2);
                        patch_out.push_str(&format!(
                            "{pad}if ({mask_gate}) {{\n{pp}{pad}  const __fv = ({vp}) ? 1 : 0;\n{pad}  if (__PUI_NUMS[__qb + {qslot}] !== __fv) {{ __PUI_NUMS[__qb + {qslot}] = __fv; __pui_prop({nvar}, 32, __fv); __pui_regFocusable({nvar}, __fv); }}\n{pad}}}\n"
                        ));
                    }
                    _ => {}
                }
            } else if name == "debugName" {
                if let UiJsxAttrValue::String(s, _) = value {
                    mount_out.push_str(&format!(
                        "{pad}__pui_setDebugName({nvar}, {});\n",
                        quote_js_str(s)
                    ));
                }
            } else if is_event_attr_name(name)
                && let UiJsxAttrValue::Expr(e, _) = value
            {
                self.compile_and_bind_event_handler(
                    mod_id, name, e, &nvar, env, slots, inst_var, mount_out, patch_out, indent,
                );
            }
        }

        // 2. Children
        if kind == IntrinsicKind::ElemText && text_children_are_flat(&node.children) {
            self.compile_flat_text_element_content(
                mod_id,
                &node.children,
                &nvar,
                env,
                slots,
                domain_id,
                mount_out,
                patch_out,
                indent,
            );
        } else {
            self.compile_jsx_children_sequence(
                mod_id,
                owner_comp,
                &node.children,
                env,
                slots,
                inst_var,
                &nvar,
                "0",
                domain_id,
                mount_out,
                patch_out,
                indent,
            );
        }

        // Insert `nvar` into `parent_expr` before `anchor_expr` AFTER configuring initial style/props/children!
        mount_out.push_str(&format!(
            "{pad}__pui_insert({parent_expr}, {nvar}, {anchor_expr});\n"
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_flat_text_element_content(
        &mut self,
        mod_id: ModuleId,
        children: &[UiJsxChild],
        node_var: &str,
        env: &BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        if children.is_empty() {
            mount_out.push_str(&format!("{pad}__pui_text({node_var}, \"\");\n"));
            return;
        }
        // Static single/multi string check
        let all_static = children.iter().all(|c| matches!(c, UiJsxChild::Text(_, _)));
        if all_static {
            let mut combined = String::new();
            for c in children {
                if let UiJsxChild::Text(t, _) = c {
                    combined.push_str(t);
                }
            }
            mount_out.push_str(&format!(
                "{pad}__pui_text({node_var}, {});\n",
                quote_js_str(&combined)
            ));
            return;
        }

        // Check if text is formatted purely from a single numeric expression (no model string reads!):
        // In that case we cache the number in `__PUI_NUMS[__qb + qslot]` (`implementation.md` Section 4)!
        if children.len() == 1
            && let UiJsxChild::Expr { expr, .. } = &children[0]
            && let Some((head, num_exprs, tails)) =
                extract_numeric_only_format(self, mod_id, env, expr)
            && num_exprs.len() == 1
        {
            let qslot = slots.alloc_num();
            let mut mp = String::new();
            let nm = self.emit_view_expr(mod_id, env, &num_exprs[0], &mut mp, indent);
            mount_out.push_str(&mp);
            mount_out.push_str(&format!(
                "{pad}{{ const __nv = +({nm}); __PUI_NUMS[__qb + {qslot}] = __nv; __pui_text({node_var}, {} + __nv + {}); }}\n",
                quote_js_str(&head),
                quote_js_str(&tails[0])
            ));

            let gate = self.dirty_gate_for_expr(mod_id, env, expr, domain_id);
            let mut pp = String::new();
            let np = self.emit_view_expr(mod_id, env, &num_exprs[0], &mut pp, indent + 2);
            patch_out.push_str(&format!(
                "{pad}if ({gate}) {{\n{pp}{pad}  const __nv = +({np});\n{pad}  if (__PUI_NUMS[__qb + {qslot}] !== __nv) {{ __PUI_NUMS[__qb + {qslot}] = __nv; __pui_text({node_var}, {} + __nv + {}); }}\n{pad}}}\n",
                quote_js_str(&head),
                quote_js_str(&tails[0])
            ));
            return;
        }

        // General dynamic text (contains model string reads or multiple expressions -> NO string cached in slots;
        // gated strictly by dirty mask!)
        let mut m_parts = Vec::new();
        let mut p_parts = Vec::new();
        let mut mp = String::new();
        let mut pp = String::new();
        let mut gates = Vec::new();
        for c in children {
            match c {
                UiJsxChild::Text(t, _) => {
                    let q = quote_js_str(t);
                    m_parts.push(q.clone());
                    p_parts.push(q);
                }
                UiJsxChild::Expr { expr, .. } => {
                    let em = self.emit_view_expr(mod_id, env, expr, &mut mp, indent);
                    let ep = self.emit_view_expr(mod_id, env, expr, &mut pp, indent + 2);
                    m_parts.push(format!("(\"\" + ({em}))"));
                    p_parts.push(format!("(\"\" + ({ep}))"));
                    gates.push(self.dirty_gate_for_expr(mod_id, env, expr, domain_id));
                }
                UiJsxChild::Element(_) => {}
            }
        }
        mount_out.push_str(&mp);
        mount_out.push_str(&format!(
            "{pad}__pui_text({node_var}, {});\n",
            m_parts.join(" + ")
        ));

        let combined_gate = combine_dirty_gates(&gates);
        patch_out.push_str(&format!(
            "{pad}if ({combined_gate}) {{\n{pp}{pad}  __pui_text({node_var}, {});\n{pad}}}\n",
            p_parts.join(" + ")
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_dynamic_text_leaf(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        env: &BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let nslot = slots.alloc_node();
        let uid = self.fresh_uid();
        let nvar = format!("__tn_{uid}");
        let mut mp = String::new();
        let vm = self.emit_view_expr(mod_id, env, expr, &mut mp, indent);
        mount_out.push_str(&mp);
        mount_out.push_str(&format!(
            "{pad}const {nvar} = __pui_create(1);\n{pad}__PUI_NODES[__nb + {nslot}] = {nvar};\n{pad}__pui_text({nvar}, \"\" + ({vm}));\n{pad}__pui_insert({parent_expr}, {nvar}, {anchor_expr});\n"
        ));
        let gate = self.dirty_gate_for_expr(mod_id, env, expr, domain_id);
        let mut pp = String::new();
        let vp = self.emit_view_expr(mod_id, env, expr, &mut pp, indent + 2);
        patch_out.push_str(&format!(
            "{pad}if ({gate}) {{\n{pp}{pad}  __pui_text(__PUI_NODES[__nb + {nslot}], \"\" + ({vp}));\n{pad}}}\n"
        ));
    }

    /// Compile a sequence of JSX children under `parent_expr` before `outer_anchor_expr`.
    /// When a dynamic region (`<Show>`, `<Switch>`, `<For>`, `<Index>`, ternary) precedes
    /// later siblings, we mount later siblings or allocate a zero-dummy-node region slot
    /// so every dynamic insertion knows its exact `beforeAnchor` host node ID!
    #[allow(clippy::too_many_arguments)]
    fn compile_jsx_children_sequence(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        children: &[UiJsxChild],
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        outer_anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        // Flatten nested fragments `<>...</>`
        let mut flat: Vec<UiJsxChild> = Vec::new();
        flatten_jsx_children(children, &mut flat);

        // Pre-allocate a `regId` (`NODES[__nb + reg_slot]`) for each child that is a dynamic region,
        // or a `static_node_slot` probe so any preceding dynamic region can resolve `__pui_nextAnchor(...)`!
        // Even cleaner: on initial mount (`mount_out`), children mount strictly left-to-right with `outer_anchor_expr`
        // (`"0"` appends in exact order!). On `patch_out`, a dynamic region `i` only needs `anchor_i` when inserting/moving
        // nodes! And what is `anchor_i` during `patch_out`?
        // For each child `k` (`0..flat.len()`), we record a `ChildAnchorRef`:
        // - if child `k` is a static single host element: its node slot `nslot` (`__PUI_NODES[__nb + nslot]`, always `> 0`!)
        // - if child `k` is a dynamic region: its `reg_id_slot` (`__pui_regFirstNode(__PUI_NODES[__nb + reg_id_slot])`)!
        // Look how clean that is: ZERO dummy nodes in the scene tree, exact anchor even between two adjacent `<Show>`s or `<For>`s!
        let n = flat.len();
        if n == 0 {
            return;
        }

        // Fast common case: single child or last dynamic child with no following siblings -> anchor is `outer_anchor_expr` directly!
        // General case: build `anchor_expr_for_patch` from following siblings' `first_node` expressions!
        // To know following siblings' slots during `patch`, if there are >= 2 children and any non-last child is dynamic,
        // we can track each child's `first_node_ts` by compiling children or pre-reserving region handle slots.
        let has_non_last_dynamic = flat
            .iter()
            .take(n.saturating_sub(1))
            .any(|c| self.is_dynamic_region_child(mod_id, env, c));

        if !has_non_last_dynamic {
            for ch in &flat {
                self.compile_one_jsx_child(
                    mod_id,
                    owner_comp,
                    ch,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    outer_anchor_expr,
                    outer_anchor_expr,
                    None,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            return;
        }

        // Pre-reserve a `node_slot` per child to hold either its host node ID (if static) or `-regId` (if region)!
        // `__pui_anchorFromSlot(__PUI_NODES[__nb + s])`:
        //   `> 0` -> that host node ID;
        //   `< 0` -> `__pui_regFirstNode(-val)` (0 if region currently empty);
        //   `0` -> 0.
        let mut tracker_slots = Vec::with_capacity(n);
        for _ in 0..n {
            tracker_slots.push(slots.alloc_node());
        }

        for (i, ch) in flat.iter().enumerate() {
            // Build patch anchor expression chaining `i+1 .. n` then `outer_anchor_expr`!
            let mut patch_anchor = outer_anchor_expr.to_owned();
            for &tslot in tracker_slots[i + 1..].iter().rev() {
                patch_anchor = format!(
                    "(__pui_slotFirstNodeInParent(__PUI_NODES[__nb + {tslot}], {parent_expr}) || {patch_anchor})"
                );
            }
            self.compile_one_jsx_child(
                mod_id,
                owner_comp,
                ch,
                env,
                slots,
                inst_var,
                parent_expr,
                outer_anchor_expr,
                &patch_anchor,
                Some(tracker_slots[i]),
                domain_id,
                mount_out,
                patch_out,
                indent,
            );
        }
    }

    fn is_dynamic_region_child(
        &self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        ch: &UiJsxChild,
    ) -> bool {
        match ch {
            UiJsxChild::Text(_, _) => false,
            UiJsxChild::Element(jn) => {
                let Some(tag) = jn.tag.as_deref() else {
                    return true;
                };
                !matches!(
                    self.resolve_jsx_tag_symbol(mod_id, tag),
                    Some(ResolvedSymbol::Intrinsic(ik)) if ik.host_node_type().is_some()
                )
            }
            UiJsxChild::Expr { expr, .. } => match expr.peel_parens() {
                UiExpr::Cond { .. }
                | UiExpr::Binary {
                    op: BinaryOp::And, ..
                }
                | UiExpr::Jsx(_) => true,
                UiExpr::Call { callee, .. }
                    if matches!(
                        callee.peel_parens(),
                        UiExpr::Member { prop, .. } if prop == "map"
                    ) =>
                {
                    true
                }
                other => self.try_resolve_slot_expr(env, other).is_some(),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_one_jsx_child(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        ch: &UiJsxChild,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        mount_anchor: &str,
        patch_anchor: &str,
        tracker_slot: Option<usize>,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let before_node_slot = slots.node_slots;
        match ch {
            UiJsxChild::Text(t, _) => {
                let nslot = slots.alloc_node();
                let uid = self.fresh_uid();
                let nvar = format!("__st_{uid}");
                mount_out.push_str(&format!(
                    "{pad}const {nvar} = __pui_create(1);\n{pad}__PUI_NODES[__nb + {nslot}] = {nvar};\n{pad}__pui_text({nvar}, {});\n{pad}__pui_insert({parent_expr}, {nvar}, {mount_anchor});\n",
                    quote_js_str(t)
                ));
                if let Some(ts) = tracker_slot {
                    mount_out.push_str(&format!("{pad}__PUI_NODES[__nb + {ts}] = {nvar};\n"));
                }
            }
            UiJsxChild::Element(jn) => {
                // Pass `patch_anchor` for dynamic regions; for static host element `mount_anchor` is used on mount!
                let is_static_host = jn.tag.as_deref().is_some_and(|t| {
                    matches!(
                        self.resolve_jsx_tag_symbol(mod_id, t),
                        Some(ResolvedSymbol::Intrinsic(ik)) if ik.host_node_type().is_some()
                    )
                });
                let eff_anchor = if is_static_host {
                    mount_anchor
                } else {
                    patch_anchor
                };
                let mut sub_mount = String::new();
                self.compile_jsx_node(
                    mod_id,
                    owner_comp,
                    jn,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    eff_anchor,
                    domain_id,
                    &mut sub_mount,
                    patch_out,
                    indent,
                );
                // Note: on initial mount left-to-right, `patch_anchor`'s tracker slots for later siblings are still `0`,
                // so `(__pui_slotFirstNode(0) || outer_anchor)` evaluates to `outer_anchor` (`mount_anchor`) automatically!
                mount_out.push_str(&sub_mount);
                if let Some(ts) = tracker_slot
                    && slots.node_slots > before_node_slot
                {
                    mount_out.push_str(&format!(
                        "{pad}__PUI_NODES[__nb + {ts}] = __PUI_NODES[__nb + {before_node_slot}];\n"
                    ));
                    patch_out.push_str(&format!(
                        "{pad}__PUI_NODES[__nb + {ts}] = __PUI_NODES[__nb + {before_node_slot}];\n"
                    ));
                }
            }
            UiJsxChild::Expr { expr, .. } => {
                self.compile_view_return_expr(
                    mod_id,
                    owner_comp,
                    expr,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    patch_anchor,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
                if let Some(ts) = tracker_slot
                    && slots.node_slots > before_node_slot
                {
                    mount_out.push_str(&format!(
                        "{pad}__PUI_NODES[__nb + {ts}] = __PUI_NODES[__nb + {before_node_slot}];\n"
                    ));
                    patch_out.push_str(&format!(
                        "{pad}__PUI_NODES[__nb + {ts}] = __PUI_NODES[__nb + {before_node_slot}];\n"
                    ));
                }
            }
        }
    }

    // ---- Child Component & Inline Slot Invocation ----

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn compile_child_component_invocation(
        &mut self,
        caller_mod_id: ModuleId,
        child_cid: usize,
        node: &UiJsxNode,
        caller_env: &mut BTreeMap<String, ViewBinding>,
        caller_slots: &mut SlotCounter,
        caller_inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let child_comp = self.prog.components[child_cid].clone();

        // Build `props_map: prop_name -> ViewBinding` in a dedicated sub-instance `childInst`
        // so component `local({...})` state, node slots, and `NUMS` slots belong cleanly to `childInst`!
        let inst_slot = caller_slots.alloc_node();
        let uid = self.fresh_uid();
        let cinst = format!("__cinst_{uid}");

        let mut props_map: BTreeMap<String, ViewBinding> = BTreeMap::new();
        let mut mount_prop_prelude = String::new();
        let mut patch_prop_prelude = String::new();

        for attr in &node.attrs {
            let UiJsxAttr::Named { name, value, .. } = attr else {
                continue;
            };
            match value {
                UiJsxAttrValue::BoolShorthand => {
                    let bkey = format!("__bool_true_{uid}_{}", sanitize_ident(name));
                    self.scalar_ast_by_ts
                        .insert(bkey, UiExpr::Bool(true, node.span));
                    props_map.insert(
                        name.clone(),
                        ViewBinding::ScalarExpr {
                            expr_ts: "true".to_owned(),
                            is_string: false,
                        },
                    );
                }
                UiJsxAttrValue::String(s, sp) => {
                    let q = quote_js_str(s);
                    self.scalar_ast_by_ts
                        .insert(q.clone(), UiExpr::String(s.clone(), *sp));
                    props_map.insert(
                        name.clone(),
                        ViewBinding::ScalarExpr {
                            expr_ts: q,
                            is_string: true,
                        },
                    );
                }
                UiJsxAttrValue::Jsx(jn) => {
                    props_map.insert(
                        name.clone(),
                        ViewBinding::SlotProp(Box::new(InlineSlotPayload {
                            caller_mod_id,
                            caller_env: caller_env.clone(),
                            kind: InlineSlotKind::Nodes(vec![UiJsxChild::Element(jn.clone())]),
                        })),
                    );
                }
                UiJsxAttrValue::Expr(e, _) => {
                    if is_event_attr_name(name) || matches!(e.peel_parens(), UiExpr::Arrow { .. }) {
                        // Could be either a handler prop `onRemove={() => ...}` OR a render-slot prop!
                        if is_event_attr_name(name) {
                            let (hid_m, cap_m, hid_p, cap_p) = self.hoist_handler_value(
                                caller_mod_id,
                                e,
                                caller_env,
                                caller_slots,
                                caller_inst_var,
                                &mut mount_prop_prelude,
                                &mut patch_prop_prelude,
                                indent,
                            );
                            let hvar = format!("__hp_h_{uid}_{}", sanitize_ident(name));
                            let cvar = format!("__hp_c_{uid}_{}", sanitize_ident(name));
                            mount_prop_prelude.push_str(&format!(
                                "{pad}const {hvar} = {hid_m}; const {cvar} = {cap_m};\n"
                            ));
                            patch_prop_prelude.push_str(&format!(
                                "{pad}const {hvar} = {hid_p}; const {cvar} = {cap_p};\n"
                            ));
                            props_map.insert(
                                name.clone(),
                                ViewBinding::HandlerProp {
                                    hid_ts: hvar,
                                    cinst_ts: cvar,
                                },
                            );
                        } else if let UiExpr::Arrow { params, body, .. } = e.peel_parens() {
                            props_map.insert(
                                name.clone(),
                                ViewBinding::SlotProp(Box::new(InlineSlotPayload {
                                    caller_mod_id,
                                    caller_env: caller_env.clone(),
                                    kind: InlineSlotKind::RenderFn {
                                        params: params.clone(),
                                        body: body.clone(),
                                    },
                                })),
                            );
                        }
                    } else if let Some(slice_b) =
                        self.try_resolve_slice_binding(caller_mod_id, caller_env, e)
                    {
                        props_map.insert(name.clone(), slice_b);
                    } else {
                        let pvar = format!("__cp_{uid}_{}", sanitize_ident(name));
                        let vm = self.emit_view_expr(
                            caller_mod_id,
                            caller_env,
                            e,
                            &mut mount_prop_prelude,
                            indent,
                        );
                        mount_prop_prelude.push_str(&format!("{pad}const {pvar} = {vm};\n"));
                        let vp = self.emit_view_expr(
                            caller_mod_id,
                            caller_env,
                            e,
                            &mut patch_prop_prelude,
                            indent,
                        );
                        patch_prop_prelude.push_str(&format!("{pad}const {pvar} = {vp};\n"));
                        let is_str = self.infer_expr_is_string(caller_mod_id, caller_env, e);
                        let subst_prop_ast = substitute_view_class_ast(
                            self.prog,
                            caller_mod_id,
                            e,
                            caller_env,
                            &self.scalar_ast_by_ts,
                            0,
                        );
                        // Record static AST for `pvar` when it contains only literals / top-level consts
                        // (or rewrite any dynamic conditions to `UiExpr::Ident(pvar)` so `child_env` can evaluate them!).
                        let child_safe_ast = make_prop_ast_child_safe(
                            &subst_prop_ast,
                            &pvar,
                            e.span(),
                            is_str || expr_guaranteed_non_nullish(&subst_prop_ast),
                        );
                        self.scalar_ast_by_ts.insert(pvar.clone(), child_safe_ast);
                        props_map.insert(
                            name.clone(),
                            ViewBinding::ScalarExpr {
                                expr_ts: pvar,
                                is_string: is_str,
                            },
                        );
                    }
                }
            }
        }

        // Attach JSX children as `children` `SlotProp`!
        if !node.children.is_empty() {
            let slot_kind = if node.children.len() == 1
                && let UiJsxChild::Expr { expr, .. } = &node.children[0]
                && let UiExpr::Arrow { params, body, .. } = expr.peel_parens()
            {
                InlineSlotKind::RenderFn {
                    params: params.clone(),
                    body: body.clone(),
                }
            } else {
                InlineSlotKind::Nodes(node.children.clone())
            };
            props_map.insert(
                "children".to_owned(),
                ViewBinding::SlotProp(Box::new(InlineSlotPayload {
                    caller_mod_id,
                    caller_env: caller_env.clone(),
                    kind: slot_kind,
                })),
            );
        }

        // Bind child component's formal parameter (`props` or `{ a, b }`)
        let mut child_env = BTreeMap::new();
        if let Some(p0) = child_comp.params.first() {
            match &p0.pattern {
                UiBindingPattern::Ident(pname, _) => {
                    // Check if component takes direct `(m: Focus<Model>)` vs `(props: { ... })`
                    if let Some(pty) = &p0.ty
                        && is_focus_wrapper(pty)
                        && props_map.len() == 1
                        && let Some((_, only_v)) = props_map.iter().next()
                    {
                        child_env.insert(pname.clone(), only_v.clone());
                    } else {
                        child_env.insert(pname.clone(), ViewBinding::PropsObject(props_map));
                    }
                }
                UiBindingPattern::Object(pat_props, _) => {
                    for pp in pat_props {
                        if let UiBindingPattern::Ident(local_n, _) = &pp.target {
                            if let Some(vb) = props_map.get(&pp.key) {
                                child_env.insert(local_n.clone(), vb.clone());
                            } else if let Some(def_e) = &pp.default {
                                let mut dp = String::new();
                                let dts = self.emit_view_expr(
                                    child_comp.module_id,
                                    &child_env,
                                    def_e,
                                    &mut dp,
                                    indent,
                                );
                                mount_prop_prelude.push_str(&dp);
                                patch_prop_prelude.push_str(&dp);
                                child_env.insert(
                                    local_n.clone(),
                                    ViewBinding::ScalarExpr {
                                        expr_ts: dts,
                                        is_string: false,
                                    },
                                );
                            }
                        }
                    }
                }
                UiBindingPattern::Array(_, _) => {}
            }
        }

        let outer_child_env = child_env.clone();
        let mut child_slots = SlotCounter::default();
        let norm = normalize_component_body(&child_comp.body);
        let mut cmount = String::new();
        let mut cpatch = String::new();
        let cpar = format!("__cpar_{uid}");
        let canc = format!("__canc_{uid}");
        let child_parent_arg = if domain_id == 0 {
            cpar.as_str()
        } else {
            parent_expr
        };
        self.compile_normalized_body(
            child_comp.module_id,
            child_cid,
            &norm,
            &mut child_env,
            &mut child_slots,
            &cinst,
            child_parent_arg,
            &canc,
            domain_id,
            &mut cmount,
            &mut cpatch,
            indent + 2,
        );

        let subtree_words = self
            .dirty
            .component_root_subtree_masks
            .get(child_cid)
            .map_or_else(|| vec![1], |m| m.words.clone());
        if !self
            .component_reports
            .iter()
            .any(|r| r.name == child_comp.local_name)
        {
            self.component_reports.push(ComponentSlotReport {
                name: child_comp.local_name.clone(),
                node_slots: child_slots.node_slots,
                num_slots: child_slots.num_slots,
                cap_num_slots: child_slots.cap_num_slots,
                cap_str_slots: child_slots.cap_str_slots,
                loc_num_slots: child_slots.loc_num_slots,
                loc_str_slots: child_slots.loc_str_slots,
                subtree_dirty_words: subtree_words,
            });
        }

        if domain_id == 0
            && (!cmount.trim().is_empty() || !cpatch.trim().is_empty())
            && let Some(mut extra_locals) =
                collect_hoisted_extra_locals(&outer_child_env, &cmount, &cpatch)
        {
            extra_locals.retain(|id| id != &cinst && id != &cpar && id != &canc);
            if extra_locals.len() <= 4 {
                let root_var = find_root_model_expr(&child_env);
                let root_ts = self
                    .layout
                    .root_type
                    .as_ref()
                    .map_or_else(|| "any".to_owned(), |rt| rt.ts_type_str(&self.layout.structs));
                let extra_params: String = extra_locals
                    .iter()
                    .map(|id| format!(", {id}: any"))
                    .collect();
                let extra_args: String = extra_locals.iter().map(|id| format!(", {id}")).collect();
                let root_wc = self.dirty.domains[0].word_count;
                let mut load_dirty = String::new();
                for w in 0..root_wc {
                    load_dirty.push_str(&format!("  const __d{w} = __PUI_DIRTY[{w}];\n"));
                }
                let cmount_fn = format!("__pui_comp_mount_{uid}");
                let cpatch_fn = format!("__pui_comp_patch_{uid}");
                self.hoisted_defs.push_str(&format!(
                    "function {cmount_fn}({root_var}: {root_ts}, {cinst}: number, {cpar}: number, {canc}: number{extra_params}): void {{\n  if ({root_var} === null) return;\n  const __nb = __PUI_INST_NB[{cinst}], __qb = __PUI_INST_QB[{cinst}];\n{cmount}}}\nfunction {cpatch_fn}({root_var}: {root_ts}, {cinst}: number, {cpar}: number, {canc}: number{extra_params}): void {{\n  if ({root_var} === null) return;\n{load_dirty}  const __nb = __PUI_INST_NB[{cinst}], __qb = __PUI_INST_QB[{cinst}];\n{cpatch}}}\n"
                ));
                if self
                    .layout
                    .root_type
                    .as_ref()
                    .is_some_and(ModelType::is_non_scalar_heap)
                {
                    self.ownership_obligations.push((
                        cmount_fn.clone(),
                        child_comp.module_id,
                        child_comp.span,
                        false,
                    ));
                    self.ownership_obligations.push((
                        cpatch_fn.clone(),
                        child_comp.module_id,
                        child_comp.span,
                        false,
                    ));
                }
                mount_out.push_str(&mount_prop_prelude);
                mount_out.push_str(&format!(
                    "{pad}{{\n{pad}  const {cinst} = __pui_allocInst({}, {}, {}, {}, {}, {});\n{pad}  __PUI_NODES[__nb + {inst_slot}] = -{cinst};\n{pad}  {cmount_fn}({root_var}, {cinst}, {parent_expr}, {anchor_expr}{extra_args});\n{pad}}}\n",
                    child_slots.node_slots,
                    child_slots.num_slots,
                    child_slots.cap_num_slots,
                    child_slots.cap_str_slots,
                    child_slots.loc_num_slots,
                    child_slots.loc_str_slots,
                ));
                patch_out.push_str(&patch_prop_prelude);
                patch_out.push_str(&format!(
                    "{pad}{{\n{pad}  const {cinst} = -__PUI_NODES[__nb + {inst_slot}];\n{pad}  {cpatch_fn}({root_var}, {cinst}, {parent_expr}, {anchor_expr}{extra_args});\n{pad}}}\n"
                ));
                return;
            }
        }

        mount_out.push_str(&mount_prop_prelude);
        let inline_cpar_m = if domain_id == 0 {
            format!("const {cpar} = {parent_expr}, {canc} = {anchor_expr};")
        } else {
            format!("const {canc} = {anchor_expr};")
        };
        mount_out.push_str(&format!(
            "{pad}{{\n{pad}  const {cinst} = __pui_allocInst({}, {}, {}, {}, {}, {});\n{pad}  __PUI_NODES[__nb + {inst_slot}] = -{cinst};\n{pad}  {inline_cpar_m}\n{pad}  {{ const __nb = __PUI_INST_NB[{cinst}], __qb = __PUI_INST_QB[{cinst}];\n{cmount}{pad}  }}\n{pad}}}\n",
            child_slots.node_slots,
            child_slots.num_slots,
            child_slots.cap_num_slots,
            child_slots.cap_str_slots,
            child_slots.loc_num_slots,
            child_slots.loc_str_slots,
        ));

        patch_out.push_str(&patch_prop_prelude);
        let inline_cpar_p = if domain_id == 0 {
            format!("const {cpar} = {parent_expr}, {canc} = {anchor_expr};")
        } else {
            format!("const {canc} = {anchor_expr};")
        };
        patch_out.push_str(&format!(
            "{pad}{{\n{pad}  const {cinst} = -__PUI_NODES[__nb + {inst_slot}];\n{pad}  {inline_cpar_p}\n{pad}  {{ const __nb = __PUI_INST_NB[{cinst}], __qb = __PUI_INST_QB[{cinst}];\n{cpatch}{pad}  }}\n{pad}}}\n"
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_inlined_slot(
        &mut self,
        owner_comp: usize,
        payload: &InlineSlotPayload,
        slot_args: &[ViewBinding],
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let mut s_env = payload.caller_env.clone();
        match &payload.kind {
            InlineSlotKind::Nodes(children) => {
                self.compile_jsx_children_sequence(
                    payload.caller_mod_id,
                    owner_comp,
                    children,
                    &mut s_env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
            }
            InlineSlotKind::RenderFn { params, body } => {
                for (i, p) in params.iter().enumerate() {
                    if let Some(pname) = p.ident_name()
                        && let Some(arg_b) = slot_args.get(i)
                    {
                        s_env.insert(pname.to_owned(), arg_b.clone());
                    }
                }
                match body {
                    UiArrowBody::Expr(e) => {
                        self.compile_view_return_expr(
                            payload.caller_mod_id,
                            owner_comp,
                            e,
                            &mut s_env,
                            slots,
                            inst_var,
                            parent_expr,
                            anchor_expr,
                            domain_id,
                            mount_out,
                            patch_out,
                            indent,
                        );
                    }
                    UiArrowBody::Block(bs) => {
                        let norm = normalize_component_body(bs);
                        self.compile_normalized_body(
                            payload.caller_mod_id,
                            owner_comp,
                            &norm,
                            &mut s_env,
                            slots,
                            inst_var,
                            parent_expr,
                            anchor_expr,
                            domain_id,
                            mount_out,
                            patch_out,
                            indent,
                        );
                    }
                }
            }
        }
    }

    // ---- Control-Flow Regions (`Show`, `Switch`/`Match`, Ternary, `Defer`, `ErrorBoundary`) ----

    #[allow(clippy::too_many_arguments)]
    fn compile_show_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let mut when_expr: Option<UiExpr> = None;
        let mut fallback_body = NormalizedViewBody::Leaf(None);
        let mut keep_alive = false;

        for attr in &node.attrs {
            if let UiJsxAttr::Named { name, value, .. } = attr {
                match name.as_str() {
                    "when" => {
                        if let UiJsxAttrValue::Expr(e, _) = value {
                            when_expr = Some(e.clone());
                        }
                    }
                    "fallback" => match value {
                        UiJsxAttrValue::Jsx(jn) => {
                            fallback_body = NormalizedViewBody::Leaf(Some(UiExpr::Jsx(jn.clone())));
                        }
                        UiJsxAttrValue::Expr(e, _) => {
                            fallback_body = NormalizedViewBody::Leaf(Some(e.clone()));
                        }
                        UiJsxAttrValue::String(s, sp) => {
                            fallback_body =
                                NormalizedViewBody::Leaf(Some(UiExpr::String(s.clone(), *sp)));
                        }
                        UiJsxAttrValue::BoolShorthand => {}
                    },
                    "keepAlive" => {
                        keep_alive = match value {
                            UiJsxAttrValue::BoolShorthand => true,
                            UiJsxAttrValue::Expr(UiExpr::Bool(b, _), _) => *b,
                            _ => true,
                        };
                    }
                    _ => {}
                }
            }
        }

        let Some(cond_e) = when_expr else {
            return;
        };

        // Check for function child `{(user) => <Home user={user} />}` receiving non-null `when`!
        let mut narrowed_param: Option<(String, UiExpr)> = None;
        let then_body = if node.children.len() == 1
            && let UiJsxChild::Expr { expr, .. } = &node.children[0]
            && let UiExpr::Arrow { params, body, .. } = expr.peel_parens()
        {
            if let Some(p0) = params.first().and_then(UiParam::ident_name) {
                narrowed_param = Some((p0.to_owned(), cond_e.clone()));
            }
            match body {
                UiArrowBody::Expr(be) => NormalizedViewBody::Leaf(Some((**be).clone())),
                UiArrowBody::Block(bs) => normalize_component_body(bs),
            }
        } else {
            NormalizedViewBody::Leaf(Some(UiExpr::Jsx(Box::new(UiJsxNode {
                tag: None,
                type_args: Vec::new(),
                attrs: Vec::new(),
                children: node.children.clone(),
                self_closing: false,
                span: node.span,
            }))))
        };

        if !keep_alive && narrowed_param.is_none() {
            let folded_when = substitute_view_class_ast(
                self.prog,
                mod_id,
                &cond_e,
                env,
                &self.scalar_ast_by_ts,
                0,
            );
            if let Some(known) = eval_static_truthiness(&folded_when) {
                let chosen = if known { &then_body } else { &fallback_body };
                self.compile_normalized_body(
                    mod_id,
                    owner_comp,
                    chosen,
                    env,
                    slots,
                    inst_var,
                    parent_expr,
                    anchor_expr,
                    domain_id,
                    mount_out,
                    patch_out,
                    indent,
                );
                return;
            }
        }

        self.compile_multi_branch_region(
            mod_id,
            owner_comp,
            &[(Some(cond_e), then_body), (None, fallback_body)],
            keep_alive,
            narrowed_param,
            env,
            slots,
            inst_var,
            parent_expr,
            anchor_expr,
            domain_id,
            mount_out,
            patch_out,
            indent,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_switch_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let mut arms: Vec<(Option<UiExpr>, NormalizedViewBody)> = Vec::new();
        for ch in &node.children {
            if let UiJsxChild::Element(match_node) = ch
                && let Some(mtag) = match_node.tag.as_deref()
                && matches!(
                    self.resolve_jsx_tag_symbol(mod_id, mtag),
                    Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionMatch))
                )
            {
                let mut when_e = None;
                for attr in &match_node.attrs {
                    if let UiJsxAttr::Named {
                        name,
                        value: UiJsxAttrValue::Expr(e, _),
                        ..
                    } = attr
                        && name == "when"
                    {
                        when_e = Some(e.clone());
                    }
                }
                let body = NormalizedViewBody::Leaf(Some(UiExpr::Jsx(Box::new(UiJsxNode {
                    tag: None,
                    type_args: Vec::new(),
                    attrs: Vec::new(),
                    children: match_node.children.clone(),
                    self_closing: false,
                    span: match_node.span,
                }))));
                arms.push((when_e, body));
            }
        }
        if arms.is_empty() {
            return;
        }
        // Append trailing empty fallback arm when no unconditional default arm is present
        if arms.iter().all(|(c, _)| c.is_some()) {
            arms.push((None, NormalizedViewBody::Leaf(None)));
        }

        self.compile_multi_branch_region(
            mod_id,
            owner_comp,
            &arms,
            false,
            None,
            env,
            slots,
            inst_var,
            parent_expr,
            anchor_expr,
            domain_id,
            mount_out,
            patch_out,
            indent,
        );
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn compile_multi_branch_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        arms: &[(Option<UiExpr>, NormalizedViewBody)],
        keep_alive: bool,
        narrowed_arm0_param: Option<(String, UiExpr)>,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        _inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let reg_slot = slots.alloc_node();
        let uid = self.fresh_uid();
        let reg_var = format!("__reg_{uid}");
        let want_var = format!("__want_{uid}");

        // Evaluate `want_var` (`0..arms.len()`, or `-1`)
        let emit_want = |this: &mut Self, target_out: &mut String, ind: usize| {
            let p = " ".repeat(ind);
            target_out.push_str(&format!("{p}let {want_var} = -1;\n"));
            for (ai, (cond_opt, _)) in arms.iter().enumerate() {
                match cond_opt {
                    Some(ce) => {
                        let mut cp = String::new();
                        let cts = this.emit_view_expr(mod_id, env, ce, &mut cp, ind + 2);
                        target_out.push_str(&format!(
                            "{p}if ({want_var} === -1) {{\n{cp}{p}  if ({cts}) {want_var} = {ai};\n{p}}}\n"
                        ));
                    }
                    None => {
                        target_out
                            .push_str(&format!("{p}if ({want_var} === -1) {want_var} = {ai};\n"));
                    }
                }
            }
        };

        // Compile each arm into its own sub-instance layout!
        struct CompiledArm {
            slots: SlotCounter,
            mount_code: String,
            patch_code: String,
            reattach_patch_code: String,
        }
        let comp_span = self.prog.components[owner_comp].span;
        let mut compiled_arms = Vec::with_capacity(arms.len());
        for (ai, (cond_opt, arm_body)) in arms.iter().enumerate() {
            let mut arm_env = env.clone();
            // Apply narrowing to `arm_env` (e.g. `route.page === "detail"` narrows `route`'s type to the `"detail"` variant struct,
            // and `<Show when={m.user}>{(user) => ...}</Show>` binds `user` to non-null `m.user`!)
            if ai == 0
                && let Some((ref np_name, ref when_src)) = narrowed_arm0_param
            {
                if let UiExpr::Ident(wn, _) = when_src.peel_parens()
                    && let Some(ViewBinding::FoundArrayRow {
                        arr_ts,
                        arr_chain,
                        idx_var,
                        ty,
                        key_field,
                        dirty_list_slot,
                    }) = arm_env.get(wn).cloned()
                {
                    arm_env.insert(
                        np_name.clone(),
                        ViewBinding::RowSlice {
                            item_ts: format!("{arr_ts}[{idx_var}]"),
                            idx_ts: idx_var,
                            arr_chain,
                            ty,
                            key_field,
                            dirty_list_slot,
                        },
                    );
                } else if let Some(mut sb) =
                    self.try_resolve_slice_binding(mod_id, &arm_env, when_src)
                {
                    if let ViewBinding::RootSlice { ref mut ty, .. } = sb
                        && let ModelType::Nullable(inner) = ty.clone()
                    {
                        *ty = *inner;
                    }
                    arm_env.insert(np_name.clone(), sb);
                } else {
                    let mut sp = String::new();
                    let vts = self.emit_view_expr(mod_id, &arm_env, when_src, &mut sp, indent + 6);
                    let is_str = self.infer_expr_is_string(mod_id, &arm_env, when_src);
                    arm_env.insert(
                        np_name.clone(),
                        ViewBinding::ScalarExpr {
                            expr_ts: format!("({vts})!"),
                            is_string: is_str,
                        },
                    );
                }
            }
            if let Some(ce) = cond_opt {
                self.apply_condition_narrowing(&mut arm_env, ce);
            }

            let outer_arm_env = arm_env.clone();
            let mut arm_slots = SlotCounter::default();
            let mut amount = String::new();
            let mut apatch = String::new();
            let binst = format!("__binst_{uid}");
            let bparent = format!("__reg_buf_{uid}");
            let banchor = format!("__reg_anc_{uid}");
            self.compile_normalized_body(
                mod_id,
                owner_comp,
                arm_body,
                &mut arm_env,
                &mut arm_slots,
                &binst,
                &bparent,
                &banchor,
                domain_id,
                &mut amount,
                &mut apatch,
                indent + 6,
            );

            let mut reattach_patch = apatch.clone();
            if domain_id == 0
                && (!amount.trim().is_empty() || !apatch.trim().is_empty())
                && let Some(mut extra_locals) =
                    collect_hoisted_extra_locals(&outer_arm_env, &amount, &apatch)
            {
                extra_locals.retain(|id| id != &binst && id != &bparent && id != &banchor);
                if extra_locals.len() <= 6 {
                    let root_var = find_root_model_expr(&arm_env);
                    let root_ts = self
                        .layout
                        .root_type
                        .as_ref()
                        .map_or_else(|| "any".to_owned(), |rt| rt.ts_type_str(&self.layout.structs));
                    let extra_params: String = extra_locals
                        .iter()
                        .map(|id| format!(", {id}: any"))
                        .collect();
                    let extra_args: String =
                        extra_locals.iter().map(|id| format!(", {id}")).collect();
                    let root_wc = self.dirty.domains[0].word_count;
                    let mut load_dirty_force = String::new();
                    for w in 0..root_wc {
                        load_dirty_force.push_str(&format!(
                            "  const __d{w} = __force_dirty ? 2147483647 : __PUI_DIRTY[{w}];\n"
                        ));
                    }
                    let arm_mount_fn = format!("__pui_arm_mount_{uid}_{ai}");
                    let arm_patch_fn = format!("__pui_arm_patch_{uid}_{ai}");
                    self.hoisted_defs.push_str(&format!(
                        "function {arm_mount_fn}({root_var}: {root_ts}, {binst}: number, {bparent}: number, {banchor}: number{extra_params}): void {{\n  if ({root_var} === null) return;\n  const __nb = __PUI_INST_NB[{binst}], __qb = __PUI_INST_QB[{binst}];\n{amount}}}\nfunction {arm_patch_fn}({root_var}: {root_ts}, {binst}: number, {bparent}: number, {banchor}: number, __force_dirty: boolean{extra_params}): void {{\n  if ({root_var} === null) return;\n{load_dirty_force}  const __nb = __PUI_INST_NB[{binst}], __qb = __PUI_INST_QB[{binst}];\n{apatch}}}\n"
                    ));
                    if self
                        .layout
                        .root_type
                        .as_ref()
                        .is_some_and(ModelType::is_non_scalar_heap)
                    {
                        self.ownership_obligations.push((
                            arm_mount_fn.clone(),
                            mod_id,
                            comp_span,
                            false,
                        ));
                        self.ownership_obligations.push((
                            arm_patch_fn.clone(),
                            mod_id,
                            comp_span,
                            false,
                        ));
                    }
                    let call_pad = " ".repeat(indent + 6);
                    amount = format!(
                        "{call_pad}{arm_mount_fn}({root_var}, {binst}, {bparent}, {banchor}{extra_args});\n"
                    );
                    reattach_patch = format!(
                        "{call_pad}{arm_patch_fn}({root_var}, {binst}, {bparent}, {banchor}, true{extra_args});\n"
                    );
                    apatch = format!(
                        "{call_pad}  {arm_patch_fn}({root_var}, {binst}, {bparent}, {banchor}, false{extra_args});\n"
                    );
                }
            }

            compiled_arms.push(CompiledArm {
                slots: arm_slots,
                mount_code: amount,
                patch_code: apatch,
                reattach_patch_code: reattach_patch,
            });
        }

        // Helper block mounting or re-attaching `want_var` on `reg_var`
        let outer_anc = format!("__oanc_{uid}");
        let emit_activate_arm = |ind: usize, is_patch: bool| -> String {
            let p = " ".repeat(ind);
            let mut s = String::new();
            for (ai, ca) in compiled_arms.iter().enumerate() {
                let kw = if ai == 0 { "if" } else { "else if" };
                s.push_str(&format!("{p}{kw} ({want_var} === {ai}) {{\n"));
                if keep_alive && is_patch {
                    s.push_str(&format!(
                        "{p}  let __binst_{uid} = __pui_regGetSavedInst({reg_var}, {ai});\n{p}  if (__binst_{uid} !== 0) {{\n{p}    __pui_regReattach({reg_var}, {ai}, {parent_expr}, {outer_anc});\n{p}    const __reg_buf_{uid} = {parent_expr}, __reg_anc_{uid} = {outer_anc};\n{p}    const __nb = __PUI_INST_NB[__binst_{uid}], __qb = __PUI_INST_QB[__binst_{uid}];\n{p}    const __d0 = 2147483647;\n{}{p}  }} else {{\n{p}    __binst_{uid} = __pui_allocInst({}, {}, {}, {}, {}, {});\n{p}    const __reg_buf_{uid} = __pui_regBeginMount({reg_var}, {ai}, __binst_{uid}), __reg_anc_{uid} = 0;\n{p}    {{ const __nb = __PUI_INST_NB[__binst_{uid}], __qb = __PUI_INST_QB[__binst_{uid}];\n{}{p}    }}\n{p}    __pui_regCommitMount({reg_var}, {ai}, {parent_expr}, {outer_anc});\n{p}  }}\n",
                        ca.reattach_patch_code,
                        ca.slots.node_slots,
                        ca.slots.num_slots,
                        ca.slots.cap_num_slots,
                        ca.slots.cap_str_slots,
                        ca.slots.loc_num_slots,
                        ca.slots.loc_str_slots,
                        ca.mount_code,
                    ));
                } else {
                    s.push_str(&format!(
                        "{p}  const __binst_{uid} = __pui_allocInst({}, {}, {}, {}, {}, {});\n{p}  const __reg_buf_{uid} = __pui_regBeginMount({reg_var}, {ai}, __binst_{uid}), __reg_anc_{uid} = 0;\n{p}  {{ const __nb = __PUI_INST_NB[__binst_{uid}], __qb = __PUI_INST_QB[__binst_{uid}];\n{}{p}  }}\n{p}  __pui_regCommitMount({reg_var}, {ai}, {parent_expr}, {outer_anc});\n",
                        ca.slots.node_slots,
                        ca.slots.num_slots,
                        ca.slots.cap_num_slots,
                        ca.slots.cap_str_slots,
                        ca.slots.loc_num_slots,
                        ca.slots.loc_str_slots,
                        ca.mount_code,
                    ));
                }
                s.push_str(&format!("{p}}}\n"));
            }
            s
        };

        // Mount code
        mount_out.push_str(&format!("{pad}{{\n{pad}  const {reg_var} = __pui_allocReg({});\n{pad}  __PUI_NODES[__nb + {reg_slot}] = -{reg_var};\n{pad}  const {outer_anc} = {anchor_expr};\n", arms.len()));
        emit_want(self, mount_out, indent + 2);
        mount_out.push_str(&emit_activate_arm(indent + 2, false));
        mount_out.push_str(&format!("{pad}}}\n"));

        // Patch code
        patch_out.push_str(&format!(
            "{pad}{{\n{pad}  const {reg_var} = -__PUI_NODES[__nb + {reg_slot}];\n{pad}  const {outer_anc} = {anchor_expr};\n"
        ));
        emit_want(self, patch_out, indent + 2);
        let ka_flag = if keep_alive { "true" } else { "false" };
        patch_out.push_str(&format!(
            "{pad}  const __cur_{uid} = __pui_regActive({reg_var});\n{pad}  if (__cur_{uid} !== {want_var}) {{\n{pad}    __pui_regDeactivate({reg_var}, {parent_expr}, {ka_flag});\n{}  }} else if ({want_var} >= 0) {{\n{pad}    const __binst_{uid} = __pui_regActiveInst({reg_var});\n{pad}    if (__binst_{uid} !== 0) {{\n{pad}      const __reg_buf_{uid} = {parent_expr}, __reg_anc_{uid} = {outer_anc};\n{pad}      const __nb = __PUI_INST_NB[__binst_{uid}], __qb = __PUI_INST_QB[__binst_{uid}];\n",
            emit_activate_arm(indent + 4, true)
        ));
        for (ai, ca) in compiled_arms.iter().enumerate() {
            let kw = if ai == 0 { "if" } else { "else if" };
            patch_out.push_str(&format!(
                "{pad}      {kw} ({want_var} === {ai}) {{\n{}{pad}      }}\n",
                ca.patch_code
            ));
        }
        patch_out.push_str(&format!("{pad}    }}\n{pad}  }}\n{pad}}}\n"));
    }

    fn apply_condition_narrowing(&self, env: &mut BTreeMap<String, ViewBinding>, cond: &UiExpr) {
        if let UiExpr::Binary {
            op: BinaryOp::StrictEq,
            left,
            right,
            ..
        } = cond.peel_parens()
            && let UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } = left.peel_parens()
            && let UiExpr::String(tag_val, _) = right.peel_parens()
            && let UiExpr::Ident(var_name, _) = object.peel_parens()
            && let Some(ViewBinding::RootSlice {
                expr_ts,
                chain,
                ty:
                    ModelType::DiscriminatedUnion {
                        tag_field,
                        variants,
                    },
            }) = env.get(var_name).cloned()
            && tag_field == *prop
            && let Some((_, sid)) = variants.iter().find(|(t, _)| t == tag_val)
        {
            let vts = self.layout.structs[*sid].ts_name.clone();
            env.insert(
                var_name.clone(),
                ViewBinding::RootSlice {
                    expr_ts: format!("({expr_ts} as {vts})"),
                    chain,
                    ty: ModelType::Struct(*sid),
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_defer_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        // `<Defer>`: mounts nothing when `__pui_view_pass === 0` and requests a wake on the next tick (`__pui_defer_pending = 1`);
        // mounts children once `__pui_view_pass > 0`!
        let pad = " ".repeat(indent);
        mount_out.push_str(&format!(
            "{pad}if (__pui_view_pass === 0) __pui_defer_pending = 1;\n"
        ));
        let cond_expr = UiExpr::Binary {
            op: BinaryOp::Gt,
            left: Box::new(UiExpr::Ident("__pui_view_pass".to_owned(), node.span)),
            right: Box::new(UiExpr::Number(0.0, "0".to_owned(), node.span)),
            span: node.span,
        };
        let body = NormalizedViewBody::Leaf(Some(UiExpr::Jsx(Box::new(UiJsxNode {
            tag: None,
            type_args: Vec::new(),
            attrs: Vec::new(),
            children: node.children.clone(),
            self_closing: false,
            span: node.span,
        }))));
        self.compile_multi_branch_region(
            mod_id,
            owner_comp,
            &[
                (Some(cond_expr), body),
                (None, NormalizedViewBody::Leaf(None)),
            ],
            false,
            None,
            env,
            slots,
            inst_var,
            parent_expr,
            anchor_expr,
            domain_id,
            mount_out,
            patch_out,
            indent,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_error_boundary_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        _inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let mut fallback_body = NormalizedViewBody::Leaf(None);
        for attr in &node.attrs {
            if let UiJsxAttr::Named { name, value, .. } = attr
                && name == "fallback"
            {
                match value {
                    UiJsxAttrValue::Jsx(jn) => {
                        fallback_body = NormalizedViewBody::Leaf(Some(UiExpr::Jsx(jn.clone())));
                    }
                    UiJsxAttrValue::Expr(e, _) => {
                        fallback_body = NormalizedViewBody::Leaf(Some(e.clone()));
                    }
                    _ => {}
                }
            }
        }
        let main_body = NormalizedViewBody::Leaf(Some(UiExpr::Jsx(Box::new(UiJsxNode {
            tag: None,
            type_args: Vec::new(),
            attrs: Vec::new(),
            children: node.children.clone(),
            self_closing: false,
            span: node.span,
        }))));

        let reg_slot = slots.alloc_node();
        let uid = self.fresh_uid();
        let reg_var = format!("__ebreg_{uid}");
        let binst = format!("__ebinst_{uid}");
        let bparent = format!("__ebbuf_{uid}");

        let root_ts = self.layout.root_type.as_ref().map_or_else(
            || "any".to_owned(),
            |rt| rt.ts_type_str(&self.layout.structs),
        );
        let root_expr = find_root_model_expr(env);

        let mut main_slots = SlotCounter::default();
        let mut main_mount = String::new();
        let mut main_patch = String::new();
        let mut main_env = env.clone();
        for val in main_env.values_mut() {
            if let ViewBinding::RootSlice { chain, ty, .. } = val {
                let expr_ts = if chain.is_empty() {
                    "__rm".to_owned()
                } else {
                    format!("__rm.{}", chain.join("."))
                };
                *val = ViewBinding::RootSlice {
                    expr_ts,
                    chain: chain.clone(),
                    ty: ty.clone(),
                };
            }
        }
        self.compile_normalized_body(
            mod_id,
            owner_comp,
            &main_body,
            &mut main_env,
            &mut main_slots,
            "__eb_i",
            "__eb_buf",
            "__eb_anc",
            domain_id,
            &mut main_mount,
            &mut main_patch,
            2,
        );

        let root_wc = self.dirty.domains[0].word_count;
        let mut load_dirty = String::new();
        for w in 0..root_wc {
            load_dirty.push_str(&format!("  const __d{w} = __PUI_DIRTY[{w}];\n"));
        }

        let body_mount_fn = format!("__pui_eb_body_mount_{uid}");
        let try_mount_fn = format!("__pui_eb_try_mount_{uid}");
        let body_patch_fn = format!("__pui_eb_body_patch_{uid}");
        let try_patch_fn = format!("__pui_eb_try_patch_{uid}");

        self.hoisted_defs.push_str(&format!(
            "function {body_mount_fn}(__rm: {root_ts}, __reg: number, __parent: number, __anchor: number): void {{\n  if (__rm === null) return;\n  const __eb_i = __pui_allocInst({}, {}, {}, {}, {}, {});\n  const __eb_buf = __pui_regBeginMount(__reg, 0, __eb_i), __eb_anc = 0;\n  {{ const __nb = __PUI_INST_NB[__eb_i], __qb = __PUI_INST_QB[__eb_i];\n{main_mount}  }}\n  __pui_regCommitMount(__reg, 0, __parent, __anchor);\n}}\n",
            main_slots.node_slots,
            main_slots.num_slots,
            main_slots.cap_num_slots,
            main_slots.cap_str_slots,
            main_slots.loc_num_slots,
            main_slots.loc_str_slots,
        ));
        self.hoisted_defs.push_str(&format!(
            "function {try_mount_fn}(__rm: {root_ts}, __reg: number, __parent: number, __anchor: number): any {{\n  if (__rm === null) return null;\n  try {{\n    {body_mount_fn}(__rm, __reg, __parent, __anchor);\n    return null;\n  }} catch (__err) {{\n    return __err === null || __err === undefined ? \"error\" : __err;\n  }}\n}}\n"
        ));
        self.hoisted_defs.push_str(&format!(
            "function {body_patch_fn}(__rm: {root_ts}, __reg: number, __eb_buf: number, __eb_anc: number): void {{\n  if (__rm === null) return;\n{load_dirty}  const __eb_i = __pui_regActiveInst(__reg);\n  if (__eb_i !== 0) {{\n    const __nb = __PUI_INST_NB[__eb_i], __qb = __PUI_INST_QB[__eb_i];\n{main_patch}  }}\n}}\n"
        ));
        self.hoisted_defs.push_str(&format!(
            "function {try_patch_fn}(__rm: {root_ts}, __reg: number, __parent: number, __anchor: number): any {{\n  if (__rm === null) return null;\n  try {{\n    {body_patch_fn}(__rm, __reg, __parent, __anchor);\n    return null;\n  }} catch (__err) {{\n    return __err === null || __err === undefined ? \"error\" : __err;\n  }}\n}}\n"
        ));

        let mut fb_slots = SlotCounter::default();
        let mut fb_mount = String::new();
        let mut fb_patch = String::new();
        let mut fb_env = env.clone();
        self.compile_normalized_body(
            mod_id,
            owner_comp,
            &fallback_body,
            &mut fb_env,
            &mut fb_slots,
            &binst,
            &bparent,
            "0",
            domain_id,
            &mut fb_mount,
            &mut fb_patch,
            indent + 4,
        );

        let eb_oanc = format!("__eboanc_{uid}");
        let fb_recover = format!(
            "{pad}    __pui_regDeactivate({reg_var}, {parent_expr}, false);\n{pad}    const {binst} = __pui_allocInst({}, {}, {}, {}, {}, {});\n{pad}    const {bparent} = __pui_regBeginMount({reg_var}, 1, {binst});\n{pad}    {{ const __nb = __PUI_INST_NB[{binst}], __qb = __PUI_INST_QB[{binst}];\n{fb_mount}{pad}    }}\n{pad}    __pui_regCommitMount({reg_var}, 1, {parent_expr}, {eb_oanc});\n{pad}    __pui_reportError(__eb_err_{uid});\n",
            fb_slots.node_slots,
            fb_slots.num_slots,
            fb_slots.cap_num_slots,
            fb_slots.cap_str_slots,
            fb_slots.loc_num_slots,
            fb_slots.loc_str_slots,
        );

        mount_out.push_str(&format!(
            "{pad}{{\n{pad}  const {reg_var} = __pui_allocReg(2);\n{pad}  __PUI_NODES[__nb + {reg_slot}] = -{reg_var};\n{pad}  const {eb_oanc} = {anchor_expr};\n{pad}  const __eb_err_{uid} = {try_mount_fn}({root_expr}, {reg_var}, {parent_expr}, {eb_oanc});\n{pad}  if (__eb_err_{uid} !== null) {{\n{fb_recover}{pad}  }}\n{pad}}}\n",
        ));

        patch_out.push_str(&format!(
            "{pad}{{\n{pad}  const {reg_var} = -__PUI_NODES[__nb + {reg_slot}];\n{pad}  const {eb_oanc} = {anchor_expr};\n{pad}  if (__pui_regActive({reg_var}) === 0) {{\n{pad}    const __eb_err_{uid} = {try_patch_fn}({root_expr}, {reg_var}, {parent_expr}, {eb_oanc});\n{pad}    if (__eb_err_{uid} !== null) {{\n{fb_recover}{pad}    }}\n{pad}  }}\n{pad}}}\n"
        ));
    }

    // ---- Lists: `<For>` (LIS Keyed Reconcile + O(1) Dirty-Row Patch), `<Index>`, `<VirtualList>` ----

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn compile_for_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        _inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        _domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let mut each_expr: Option<UiExpr> = None;
        let mut key_arrow: Option<UiExpr> = None;
        let mut where_arrow: Option<UiExpr> = None;
        let mut order_arrow: Option<UiExpr> = None;

        for attr in &node.attrs {
            if let UiJsxAttr::Named {
                name,
                value: UiJsxAttrValue::Expr(e, _),
                ..
            } = attr
            {
                match name.as_str() {
                    "each" => each_expr = Some(e.clone()),
                    "key" => key_arrow = Some(e.clone()),
                    "where" => where_arrow = Some(e.clone()),
                    "order" => order_arrow = Some(e.clone()),
                    _ => {}
                }
            }
        }

        // Unwrap `each={select(arr, { where, order })}` seamlessly!
        if let Some(ref ee) = each_expr.clone()
            && let UiExpr::Call { callee, args, .. } = ee.peel_parens()
            && matches!(
                self.prog.resolve_member_symbol(mod_id, callee),
                Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Select))
            )
            && let Some(UiCallArg::Expr(base_arr)) = args.first()
        {
            each_expr = Some(base_arr.clone());
            if let Some(UiCallArg::Expr(opts)) = args.get(1)
                && let UiExpr::Object(props, _) = opts.peel_parens()
            {
                for p in props {
                    if let UiObjProp::KeyVal { key, value, .. } = p {
                        if key == "where" && where_arrow.is_none() {
                            where_arrow = Some(value.clone());
                        } else if key == "order" && order_arrow.is_none() {
                            order_arrow = Some(value.clone());
                        }
                    }
                }
            }
        }

        let Some(each_e) = each_expr else {
            return;
        };
        let Some((row_item_name, row_idx_name, row_norm_body)) = extract_list_render_child(node)
        else {
            return;
        };

        // Resolve array path, element type, element domain, and dirty-row buffer slot!
        let (arr_ts_m, arr_chain, elem_ty) = self.resolve_list_array_source(mod_id, env, &each_e);
        let elem_dom = self
            .layout
            .elem_type_to_domain
            .get(&elem_ty)
            .copied()
            .unwrap_or(0);
        let key_field = extract_key_field_from_arrow(self.layout, &elem_ty, &key_arrow)
            .or_else(|| infer_default_key_field(self.layout, &elem_ty));
        let dirty_slot = self.dirty_list_slots.get(&arr_chain).copied().unwrap_or(0);
        if !arr_chain.is_empty() {
            self.ensure_lens(
                LensKind::ArrayRow {
                    array_path: arr_chain.clone(),
                    elem_type: elem_ty.clone(),
                    key_field: key_field.clone(),
                    dirty_list_slot: dirty_slot,
                },
                elem_ty.clone(),
            );
        }

        // Compile hoisted row mount & patch functions (`__pui_row_<fid>_mount`, `__pui_row_<fid>_patch`)
        let fid = self.fresh_region_id();
        let elem_ts = elem_ty.ts_type_str(&self.layout.structs);
        let mut row_env = env.clone();
        // Inside hoisted row fn, any outer scalar/root bindings needed by row body are passed via `m` (`RootSlice` at `"__rm"`)
        let root_ts = self.layout.root_type.as_ref().map_or_else(
            || "any".to_owned(),
            |rt| rt.ts_type_str(&self.layout.structs),
        );
        for val in row_env.values_mut() {
            if let ViewBinding::RootSlice { chain, ty, .. } = val {
                let expr_ts = if chain.is_empty() {
                    "__rm".to_owned()
                } else {
                    format!("__rm.{}", chain.join("."))
                };
                *val = ViewBinding::RootSlice {
                    expr_ts,
                    chain: chain.clone(),
                    ty: ty.clone(),
                };
            }
        }
        row_env.insert(
            row_item_name.clone(),
            ViewBinding::RowSlice {
                item_ts: "__item".to_owned(),
                idx_ts: "__rawIdx".to_owned(),
                arr_chain: arr_chain.clone(),
                ty: elem_ty.clone(),
                key_field: key_field.clone(),
                dirty_list_slot: dirty_slot,
            },
        );
        if let Some(ref idx_n) = row_idx_name {
            row_env.insert(
                idx_n.clone(),
                ViewBinding::ScalarExpr {
                    expr_ts: "__visIdx".to_owned(),
                    is_string: false,
                },
            );
        }

        let mut row_slots = SlotCounter::default();
        let mut row_mount = String::new();
        let mut row_patch = String::new();
        self.compile_normalized_body(
            mod_id,
            owner_comp,
            &row_norm_body,
            &mut row_env,
            &mut row_slots,
            "__rinst",
            "__rparent",
            "0",
            elem_dom,
            &mut row_mount,
            &mut row_patch,
            2,
        );

        let row_mount_fn = format!("__pui_row_{fid}_mount");
        let row_patch_fn = format!("__pui_row_{fid}_patch");
        self.hoisted_defs.push_str(&format!(
            "function {row_mount_fn}(__rm: {root_ts}, __item: {elem_ts}, __visIdx: number, __rawIdx: number, __listId: number, __rowPos: number): number {{\n  if (__rm === null || __item === null) return 0;\n  const __rinst = __pui_allocInst({}, {}, {}, {}, {}, {});\n  const __rparent = __pui_listBeginRowMount(__listId, __rowPos, __rinst);\n  const __nb = __PUI_INST_NB[__rinst], __qb = __PUI_INST_QB[__rinst];\n{row_mount}  return __rinst;\n}}\n",
            row_slots.node_slots,
            row_slots.num_slots,
            row_slots.cap_num_slots,
            row_slots.cap_str_slots,
            row_slots.loc_num_slots,
            row_slots.loc_str_slots,
        ));
        self.hoisted_defs.push_str(&format!(
            "function {row_patch_fn}(__rm: {root_ts}, __item: {elem_ts}, __visIdx: number, __rawIdx: number, __rinst: number, __d0: number): void {{\n  if (__rm === null || __item === null) return;\n  const __nb = __PUI_INST_NB[__rinst], __qb = __PUI_INST_QB[__rinst];\n{row_patch}}}\n"
        ));
        if elem_ty.is_non_scalar_heap() {
            self.ownership_obligations
                .push((row_patch_fn.clone(), mod_id, node.span, false));
        }

        // Inline key expression on `__el` and `__vi`
        let key_expr_ts = self.emit_inline_arrow_1_or_2(
            mod_id,
            env,
            key_arrow.as_ref(),
            "__el",
            "__vi",
            key_field.as_ref().map(|(k, _)| format!("__el.{k}")),
        );

        let root_expr = find_root_model_expr(env);

        // Emit hoisted list reconcile helper `__pui_reconcile_for_<fid>(__rm, __listId, __parent, __anchor, __elemDirty)`
        let reconcile_fn = format!("__pui_reconcile_for_{fid}");
        let mut rec_body = String::new();
        rec_body.push_str(&format!(
            "function {reconcile_fn}(__rm: {root_ts}, __arr: {elem_ts}[], __listId: number, __parent: number, __anchor: number, __elemDirty: number): void {{\n  if (__rm === null) return;\n  const __rawLen = __arr.length;\n  const __vis: number[] = [];\n"
        ));
        if let Some(ref wa) = where_arrow {
            let pred_ts = self.emit_inline_arrow_for_reconcile(mod_id, env, wa, "__el", "__ri");
            rec_body.push_str(&format!(
                "  for (let __ri = 0; __ri < __rawLen; __ri++) {{ const __el = __arr[__ri]; if ({pred_ts}) __vis.push(__ri); }}\n"
            ));
        } else {
            rec_body.push_str("  for (let __ri = 0; __ri < __rawLen; __ri++) __vis.push(__ri);\n");
        }
        if let Some(ref oa) = order_arrow {
            let cmp_ts = self.emit_inline_arrow_2_for_reconcile(mod_id, env, oa, "__ea", "__eb");
            // Stable insertion sort on `__vis` (zero closure!)
            rec_body.push_str(&format!(
                "  for (let __si = 1; __si < __vis.length; __si++) {{\n    const __sv = __vis[__si];\n    let __sj = __si - 1;\n    while (__sj >= 0) {{\n      const __ea = __arr[__vis[__sj]], __eb = __arr[__sv];\n      if (({cmp_ts}) > 0) {{ __vis[__sj + 1] = __vis[__sj]; __sj--; }} else break;\n    }}\n    __vis[__sj + 1] = __sv;\n  }}\n"
            ));
        }
        rec_body.push_str(&format!(
            "  const __newLen = __vis.length;\n  const __newKeys: any[] = [];\n  for (let __vi = 0; __vi < __newLen; __vi++) {{ const __el = __arr[__vis[__vi]]; __newKeys.push({key_expr_ts}); }}\n  __pui_checkUniqueKeys(__newKeys);\n  const __oldKeys = __pui_listKeys(__listId);\n  const __oldInsts = __pui_listInsts(__listId);\n  const __oldLen = __oldKeys.length;\n"
        ));
        // Prefix + Suffix + LIS keyed reconcile!
        rec_body.push_str(&format!(
            "  let __start = 0;\n  while (__start < __oldLen && __start < __newLen && __oldKeys[__start] === __newKeys[__start]) {{\n    if (__elemDirty !== 0) {row_patch_fn}(__rm, __arr[__vis[__start]], __start, __vis[__start], __oldInsts[__start], __elemDirty);\n    __start++;\n  }}\n  let __oldEnd = __oldLen - 1, __newEnd = __newLen - 1;\n  while (__oldEnd >= __start && __newEnd >= __start && __oldKeys[__oldEnd] === __newKeys[__newEnd]) {{\n    if (__elemDirty !== 0) {row_patch_fn}(__rm, __arr[__vis[__newEnd]], __newEnd, __vis[__newEnd], __oldInsts[__oldEnd], __elemDirty);\n    __oldEnd--; __newEnd--;\n  }}\n  __pui_listPrepareNext(__listId, __newLen);\n  for (let __i = 0; __i < __start; __i++) __pui_listCopyOldSlot(__listId, __i, __i, __newKeys[__i]);\n  for (let __k = 1; __oldEnd + __k < __oldLen; __k++) __pui_listCopyOldSlot(__listId, __oldEnd + __k, __newEnd + __k, __newKeys[__newEnd + __k]);\n  if (__start > __oldEnd) {{\n    const __anc = (__newEnd + 1 < __newLen) ? __pui_listRowFirstNode(__listId, __newEnd + 1) : __anchor;\n    for (let __ni = __start; __ni <= __newEnd; __ni++) {{\n      {row_mount_fn}(__rm, __arr[__vis[__ni]], __ni, __vis[__ni], __listId, __ni);\n      __pui_listCommitRowInsert(__listId, __ni, __newKeys[__ni], __parent, __anc);\n    }}\n  }} else if (__start > __newEnd) {{\n    for (let __oi = __start; __oi <= __oldEnd; __oi++) __pui_listDestroyOldRow(__listId, __oi);\n  }} else {{\n    const __midCnt = __newEnd - __start + 1;\n    const __oldMap: any = new Map();\n    for (let __oi = __start; __oi <= __oldEnd; __oi++) __oldMap.set(__oldKeys[__oi], __oi);\n    const __src = new Int32Array(__midCnt);\n    const __usedOld = new Uint8Array(__oldLen);\n    for (let __mi = 0; __mi < __midCnt; __mi++) {{\n      const __k = __newKeys[__start + __mi];\n      const __found = __oldMap.get(__k);\n      if (__found !== undefined) {{ __src[__mi] = __found + 1; __usedOld[__found] = 1; }} else __src[__mi] = 0;\n    }}\n    for (let __oi = __start; __oi <= __oldEnd; __oi++) if (__usedOld[__oi] === 0) __pui_listDestroyOldRow(__listId, __oi);\n    const __inLis = __pui_computeLisMask(__src, __midCnt);\n    let __nextAnc = (__newEnd + 1 < __newLen) ? __pui_listRowFirstNode(__listId, __newEnd + 1) : __anchor;\n    for (let __mi = __midCnt - 1; __mi >= 0; __mi--) {{\n      const __ni = __start + __mi;\n      const __s = __src[__mi];\n      if (__s === 0) {{\n        {row_mount_fn}(__rm, __arr[__vis[__ni]], __ni, __vis[__ni], __listId, __ni);\n        __pui_listCommitRowInsert(__listId, __ni, __newKeys[__ni], __parent, __nextAnc);\n      }} else {{\n        const __oi = __s - 1;\n        __pui_listCopyOldSlot(__listId, __oi, __ni, __newKeys[__ni]);\n        if (__elemDirty !== 0 || __vis[__ni] !== __oi) {row_patch_fn}(__rm, __arr[__vis[__ni]], __ni, __vis[__ni], __oldInsts[__oi], __elemDirty || 2147483647);\n        if (__inLis[__mi] === 0) __pui_listMoveRow(__listId, __ni, __parent, __nextAnc);\n      }}\n      __nextAnc = __pui_listRowFirstNode(__listId, __ni) || __nextAnc;\n    }}\n  }}\n  __pui_listFinishNext(__listId);\n}}\n"
        ));
        self.hoisted_defs.push_str(&rec_body);

        let list_slot_node = slots.alloc_node();
        let uid = self.fresh_uid();
        let lid_var = format!("__for_{uid}");

        // Mount
        mount_out.push_str(&format!(
            "{pad}{{\n{pad}  const {lid_var} = __pui_allocList();\n{pad}  __PUI_NODES[__nb + {list_slot_node}] = -({lid_var} + 1000000);\n{pad}  {reconcile_fn}({root_expr}, {arr_ts_m}, {lid_var}, {parent_expr}, {anchor_expr}, 2147483647);\n{pad}}}\n"
        ));

        // Patch: compute `struct_gate` vs O(1) `dirty_rows` fast path!
        let mut struct_paths = BTreeSet::new();
        if !arr_chain.is_empty() {
            struct_paths.insert(ModelPath::ArrayStructure(arr_chain.clone()));
        } else {
            struct_paths.insert(ModelPath::Field(Vec::new()));
        }
        if let Some(ref wa) = where_arrow {
            self.collect_root_reads_in_expr(mod_id, env, wa, &mut struct_paths);
        }
        if let Some(ref oa) = order_arrow {
            self.collect_root_reads_in_expr(mod_id, env, oa, &mut struct_paths);
        }
        let struct_mask = self.dirty.domains[0].read_mask_for(&struct_paths);
        let struct_gate = if struct_mask.is_zero() {
            "false".to_owned()
        } else {
            struct_mask.ts_test_expr("__d")
        };

        let elem_gate = if arr_chain.is_empty() {
            "true".to_owned()
        } else {
            let em = self.dirty.domains[0].read_mask_for(std::iter::once(
                &ModelPath::ArrayElements(arr_chain.clone()),
            ));
            if em.is_zero() {
                "false".to_owned()
            } else {
                em.ts_test_expr("__d")
            }
        };

        let has_where_or_order = where_arrow.is_some() || order_arrow.is_some();
        let edom_dirty_expr = if elem_dom > 0 {
            format!("(__PUI_EDOM_DIRTY[{elem_dom}] || 2147483647)")
        } else {
            "2147483647".to_owned()
        };

        if !has_where_or_order && !arr_chain.is_empty() {
            // Fast O(1) dirty-row patch when `!(struct_gate)` and `__pui_dirtyRowCount(dirty_slot) > 0`!
            patch_out.push_str(&format!(
                "{pad}{{\n{pad}  const {lid_var} = (-__PUI_NODES[__nb + {list_slot_node}]) - 1000000;\n{pad}  if ({struct_gate}) {{\n{pad}    {reconcile_fn}({root_expr}, {arr_ts_m}, {lid_var}, {parent_expr}, {anchor_expr}, {edom_dirty_expr});\n{pad}  }} else if ({elem_gate}) {{\n{pad}    const __drc = __pui_dirtyRowCount({dirty_slot});\n{pad}    const __insts_p = __pui_listInsts({lid_var});\n{pad}    if (__drc > 0 && __insts_p.length === {arr_ts_m}.length) {{\n{pad}      for (let __dk = 0; __dk < __drc; __dk++) {{\n{pad}        const __ri = __pui_dirtyRowIdx({dirty_slot}, __dk);\n{pad}        const __rmask = __pui_dirtyRowMask({dirty_slot}, __dk);\n{pad}        if (__ri >= 0 && __ri < __insts_p.length) {row_patch_fn}({root_expr}, {arr_ts_m}[__ri], __ri, __ri, __insts_p[__ri], __rmask);\n{pad}      }}\n{pad}    }} else {{\n{pad}      {reconcile_fn}({root_expr}, {arr_ts_m}, {lid_var}, {parent_expr}, {anchor_expr}, {edom_dirty_expr});\n{pad}    }}\n{pad}  }}\n{pad}}}\n"
            ));
        } else {
            patch_out.push_str(&format!(
                "{pad}{{\n{pad}  const {lid_var} = (-__PUI_NODES[__nb + {list_slot_node}]) - 1000000;\n{pad}  if ({struct_gate} || {elem_gate}) {{\n{pad}    {reconcile_fn}({root_expr}, {arr_ts_m}, {lid_var}, {parent_expr}, {anchor_expr}, {edom_dirty_expr});\n{pad}  }}\n{pad}}}\n"
            ));
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn compile_index_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        _inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let mut each_expr: Option<UiExpr> = None;
        for attr in &node.attrs {
            if let UiJsxAttr::Named {
                name,
                value: UiJsxAttrValue::Expr(e, _),
                ..
            } = attr
                && name == "each"
            {
                each_expr = Some(e.clone());
            }
        }
        let Some(each_e) = each_expr else {
            return;
        };
        let Some((val_name, idx_name, row_norm)) = extract_list_render_child(node) else {
            return;
        };

        let mut mp = String::new();
        let arr_ts = self.emit_view_expr(mod_id, env, &each_e, &mut mp, indent + 2);
        let root_expr = find_root_model_expr(env);
        let root_ts = self.layout.root_type.as_ref().map_or_else(
            || "any".to_owned(),
            |rt| rt.ts_type_str(&self.layout.structs),
        );

        let fid = self.fresh_region_id();
        let mut row_env = env.clone();
        for val in row_env.values_mut() {
            if let ViewBinding::RootSlice { chain, ty, .. } = val {
                let expr_ts = if chain.is_empty() {
                    "__rm".to_owned()
                } else {
                    format!("__rm.{}", chain.join("."))
                };
                *val = ViewBinding::RootSlice {
                    expr_ts,
                    chain: chain.clone(),
                    ty: ty.clone(),
                };
            }
        }
        row_env.insert(
            val_name,
            ViewBinding::ScalarExpr {
                expr_ts: "__val".to_owned(),
                is_string: false,
            },
        );
        if let Some(inm) = idx_name {
            row_env.insert(
                inm,
                ViewBinding::ScalarExpr {
                    expr_ts: "__idx".to_owned(),
                    is_string: false,
                },
            );
        }

        let mut row_slots = SlotCounter::default();
        let mut rmount = String::new();
        let mut rpatch = String::new();
        self.compile_normalized_body(
            mod_id,
            owner_comp,
            &row_norm,
            &mut row_env,
            &mut row_slots,
            "__rinst",
            "__rparent",
            "0",
            domain_id,
            &mut rmount,
            &mut rpatch,
            2,
        );

        let rmount_fn = format!("__pui_idx_{fid}_mount");
        let rpatch_fn = format!("__pui_idx_{fid}_patch");
        self.hoisted_defs.push_str(&format!(
            "function {rmount_fn}(__rm: {root_ts}, __val: any, __idx: number, __listId: number): void {{\n  if (__rm === null) return;\n  const __rinst = __pui_allocInst({}, {}, {}, {}, {}, {});\n  const __rparent = __pui_listBeginRowMount(__listId, __idx, __rinst);\n  const __nb = __PUI_INST_NB[__rinst], __qb = __PUI_INST_QB[__rinst];\n{rmount}}}\n",
            row_slots.node_slots,
            row_slots.num_slots,
            row_slots.cap_num_slots,
            row_slots.cap_str_slots,
            row_slots.loc_num_slots,
            row_slots.loc_str_slots,
        ));
        self.hoisted_defs.push_str(&format!(
            "function {rpatch_fn}(__rm: {root_ts}, __val: any, __idx: number, __rinst: number): void {{\n  if (__rm === null) return;\n  const __d0 = 2147483647;\n  const __nb = __PUI_INST_NB[__rinst], __qb = __PUI_INST_QB[__rinst];\n{rpatch}}}\n"
        ));

        let list_slot_node = slots.alloc_node();
        let uid = self.fresh_uid();
        let lid_var = format!("__idxlist_{uid}");

        mount_out.push_str(&format!(
            "{pad}{{\n{mp}{pad}  const {lid_var} = __pui_allocList();\n{pad}  __PUI_NODES[__nb + {list_slot_node}] = -({lid_var} + 1000000);\n{pad}  const __newN = {arr_ts}.length;\n{pad}  __pui_listPrepareNext({lid_var}, __newN);\n{pad}  for (let __i = 0; __i < __newN; __i++) {{\n{pad}    {rmount_fn}({root_expr}, {arr_ts}[__i], __i, {lid_var});\n{pad}    __pui_listCommitRowInsert({lid_var}, __i, __i, {parent_expr}, {anchor_expr});\n{pad}  }}\n{pad}  __pui_listFinishNext({lid_var});\n{pad}}}\n"
        ));

        let gate = self.dirty_gate_for_expr(mod_id, env, &each_e, domain_id);
        patch_out.push_str(&format!(
            "{pad}if ({gate}) {{\n{mp}{pad}  const {lid_var} = (-__PUI_NODES[__nb + {list_slot_node}]) - 1000000;\n{pad}  const __oldInsts = __pui_listInsts({lid_var});\n{pad}  const __oldN = __oldInsts.length, __newN = {arr_ts}.length;\n{pad}  __pui_listPrepareNext({lid_var}, __newN);\n{pad}  const __minN = __oldN < __newN ? __oldN : __newN;\n{pad}  for (let __i = 0; __i < __minN; __i++) {{ __pui_listCopyOldSlot({lid_var}, __i, __i, __i); {rpatch_fn}({root_expr}, {arr_ts}[__i], __i, __oldInsts[__i]); }}\n{pad}  for (let __i = __minN; __i < __newN; __i++) {{ {rmount_fn}({root_expr}, {arr_ts}[__i], __i, {lid_var}); __pui_listCommitRowInsert({lid_var}, __i, __i, {parent_expr}, {anchor_expr}); }}\n{pad}  for (let __i = __newN; __i < __oldN; __i++) __pui_listDestroyOldRow({lid_var}, __i);\n{pad}  __pui_listFinishNext({lid_var});\n{pad}}}\n"
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_virtual_list_region(
        &mut self,
        mod_id: ModuleId,
        owner_comp: usize,
        node: &UiJsxNode,
        env: &mut BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        parent_expr: &str,
        anchor_expr: &str,
        domain_id: usize,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        // `<VirtualList>` wraps a `<Scroll>` container (`type 0`) and mounts ONLY the visible row window!
        let pad = " ".repeat(indent);
        let scroll_slot = slots.alloc_node();
        let uid = self.fresh_uid();
        let svar = format!("__vlscroll_{uid}");
        mount_out.push_str(&format!(
            "{pad}const {svar} = __pui_create(0);\n{pad}__PUI_NODES[__nb + {scroll_slot}] = {svar};\n"
        ));
        patch_out.push_str(&format!(
            "{pad}const {svar} = __PUI_NODES[__nb + {scroll_slot}];\n"
        ));

        let sp = node.span;
        let find_num_attr = |names: &[&str], default_val: f64| -> UiExpr {
            for attr in &node.attrs {
                if let UiJsxAttr::Named { name, value, .. } = attr
                    && names.contains(&name.as_str())
                {
                    match value {
                        UiJsxAttrValue::Expr(e, _) => return e.clone(),
                        UiJsxAttrValue::String(s, _) => {
                            if let Ok(v) = s.parse::<f64>() {
                                return UiExpr::Number(v, s.clone(), sp);
                            }
                        }
                        _ => {}
                    }
                }
            }
            UiExpr::Number(default_val, default_val.to_string(), sp)
        };

        let has_window_prop = node.attrs.iter().any(|a| {
            matches!(
                a,
                UiJsxAttr::Named { name, .. }
                    if matches!(
                        name.as_str(),
                        "rowHeight"
                            | "estimateHeight"
                            | "itemHeight"
                            | "viewportHeight"
                            | "height"
                            | "scrollTop"
                            | "scrollOffset"
                    )
            )
        });

        let mut windowed_node = node.clone();
        if has_window_prop {
            let row_h = find_num_attr(&["rowHeight", "estimateHeight", "itemHeight"], 32.0);
            let view_h = find_num_attr(&["viewportHeight", "height"], 240.0);
            let scroll_y = find_num_attr(&["scrollTop", "scrollOffset"], 0.0);
            let overscan = find_num_attr(&["overscan"], 2.0);

            let idx_id = UiExpr::Ident("__vli".to_owned(), sp);
            // `(__vli + 1 + overscan) * rowH > scrollTop && (__vli - overscan) * rowH < scrollTop + viewH`
            let one = UiExpr::Number(1.0, "1".to_owned(), sp);
            let upper_rows = UiExpr::Binary {
                op: BinaryOp::Add,
                left: Box::new(UiExpr::Binary {
                    op: BinaryOp::Add,
                    left: Box::new(idx_id.clone()),
                    right: Box::new(one),
                    span: sp,
                }),
                right: Box::new(overscan.clone()),
                span: sp,
            };
            let cond_lo = UiExpr::Binary {
                op: BinaryOp::Gt,
                left: Box::new(UiExpr::Binary {
                    op: BinaryOp::Mul,
                    left: Box::new(upper_rows),
                    right: Box::new(row_h.clone()),
                    span: sp,
                }),
                right: Box::new(scroll_y.clone()),
                span: sp,
            };
            let lower_rows = UiExpr::Binary {
                op: BinaryOp::Sub,
                left: Box::new(idx_id),
                right: Box::new(overscan),
                span: sp,
            };
            let cond_hi = UiExpr::Binary {
                op: BinaryOp::Lt,
                left: Box::new(UiExpr::Binary {
                    op: BinaryOp::Mul,
                    left: Box::new(lower_rows),
                    right: Box::new(row_h),
                    span: sp,
                }),
                right: Box::new(UiExpr::Binary {
                    op: BinaryOp::Add,
                    left: Box::new(scroll_y),
                    right: Box::new(view_h),
                    span: sp,
                }),
                span: sp,
            };
            let window_pred = UiExpr::Binary {
                op: BinaryOp::And,
                left: Box::new(cond_lo),
                right: Box::new(cond_hi),
                span: sp,
            };
            let synth_arrow = UiExpr::Arrow {
                is_async: false,
                type_params: Vec::new(),
                params: vec![
                    UiParam {
                        pattern: UiBindingPattern::Ident("__vlit".to_owned(), sp),
                        ty: None,
                        optional: false,
                        is_rest: false,
                        default: None,
                        span: sp,
                    },
                    UiParam {
                        pattern: UiBindingPattern::Ident("__vli".to_owned(), sp),
                        ty: None,
                        optional: false,
                        is_rest: false,
                        default: None,
                        span: sp,
                    },
                ],
                ret_ty: None,
                body: UiArrowBody::Expr(Box::new(window_pred)),
                span: sp,
            };
            windowed_node
                .attrs
                .retain(|a| !matches!(a, UiJsxAttr::Named { name, .. } if name == "where"));
            windowed_node.attrs.push(UiJsxAttr::Named {
                name: "where".to_owned(),
                name_span: sp,
                value: UiJsxAttrValue::Expr(synth_arrow, sp),
                span: sp,
            });
        }

        self.compile_for_region(
            mod_id,
            owner_comp,
            &windowed_node,
            env,
            slots,
            inst_var,
            &svar,
            "0",
            domain_id,
            mount_out,
            patch_out,
            indent,
        );
        mount_out.push_str(&format!(
            "{pad}__pui_insert({parent_expr}, {svar}, {anchor_expr});\n"
        ));
    }

    // ---- Hoisted Event Handlers & Hit-Table Binding ----

    #[allow(clippy::too_many_arguments)]
    fn compile_and_bind_event_handler(
        &mut self,
        mod_id: ModuleId,
        event_name: &str,
        expr: &UiExpr,
        node_var: &str,
        env: &BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let ev_kind = event_kind_code(event_name);
        let mut mp = String::new();
        let mut pp = String::new();
        let (hid_m, cap_m, hid_p, cap_p) =
            self.hoist_handler_value(mod_id, expr, env, slots, inst_var, &mut mp, &mut pp, indent);
        mount_out.push_str(&mp);
        mount_out.push_str(&format!(
            "{pad}__pui_bindHit({node_var}, {ev_kind}, {hid_m}, {cap_m});\n"
        ));
        patch_out.push_str(&pp);
        patch_out.push_str(&format!(
            "{pad}__pui_bindHit({node_var}, {ev_kind}, {hid_p}, {cap_p});\n"
        ));
    }

    /// Hoist an event handler arrow `(...ev) => ...` or handler-prop reference into `(handlerIdExpr, capInstExpr)`.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn hoist_handler_value(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        env: &BTreeMap<String, ViewBinding>,
        slots: &mut SlotCounter,
        inst_var: &str,
        mount_out: &mut String,
        patch_out: &mut String,
        indent: usize,
    ) -> (String, String, String, String) {
        let pad = " ".repeat(indent);
        // 1. Direct handler prop forwarding: `onPress={props.onRemove}` or `onPress={onRemove}`
        if let Some(hp) = resolve_handler_prop_binding(env, expr) {
            return (
                hp.hid_ts.clone(),
                hp.cinst_ts.clone(),
                hp.hid_ts,
                hp.cinst_ts,
            );
        }

        let UiExpr::Arrow { params, body, .. } = expr.peel_parens() else {
            return (
                "0".to_owned(),
                "0".to_owned(),
                "0".to_owned(),
                "0".to_owned(),
            );
        };

        let hid = self.next_handler_id;
        self.next_handler_id += 1;

        // Collect event parameters (`(text) => ...`, `(dx, dy) => ...`)
        let mut ev_param_map = BTreeMap::new();
        for (pi, p) in params.iter().enumerate() {
            if let Some(pname) = p.ident_name() {
                let ev_expr = match pi {
                    0 => "__ev0".to_owned(),
                    1 => "__ev1".to_owned(),
                    _ => "0".to_owned(),
                };
                ev_param_map.insert(pname.to_owned(), ev_expr);
            }
        }

        // Capture needed scalar/row-key/handler-prop values from `env` into `inst_var`'s `CAP_NUM` / `CAP_STR`!
        let mut cap_env: BTreeMap<String, HandlerBinding> = BTreeMap::new();
        for (ev_k, ev_v) in &ev_param_map {
            cap_env.insert(ev_k.clone(), HandlerBinding::EventArg(ev_v.clone()));
        }

        let mut referenced = BTreeSet::new();
        match body {
            UiArrowBody::Expr(be) => collect_idents_in_expr(be, &mut referenced),
            UiArrowBody::Block(bs) => {
                for st in bs {
                    collect_idents_in_stmt(st, &mut referenced);
                }
            }
        }

        for name in &referenced {
            if cap_env.contains_key(name) {
                continue;
            }
            let Some(vb) = env.get(name) else {
                continue;
            };
            self.capture_view_binding_for_handler(
                name,
                vb,
                slots,
                inst_var,
                &mut cap_env,
                mount_out,
                patch_out,
                &pad,
            );
        }

        let mut h_body = String::new();
        let mut h_locals = BTreeMap::new();
        match body {
            UiArrowBody::Expr(be) => {
                self.emit_handler_action_expr(mod_id, be, &cap_env, &h_locals, &mut h_body, 4);
            }
            UiArrowBody::Block(bs) => {
                self.emit_handler_block(mod_id, bs, &cap_env, &mut h_locals, &mut h_body, 4);
            }
        }

        self.handler_cases.push(HoistedHandlerCase {
            handler_id: hid,
            body_ts: h_body,
        });

        let hid_s = hid.to_string();
        (
            hid_s.clone(),
            inst_var.to_owned(),
            hid_s,
            inst_var.to_owned(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_view_binding_for_handler(
        &mut self,
        name: &str,
        vb: &ViewBinding,
        slots: &mut SlotCounter,
        inst_var: &str,
        cap_env: &mut BTreeMap<String, HandlerBinding>,
        mount_out: &mut String,
        patch_out: &mut String,
        pad: &str,
    ) {
        match vb {
            ViewBinding::RootSlice { chain, ty, .. } => {
                let lens_kind = if chain.is_empty() {
                    LensKind::Root
                } else {
                    LensKind::StructPath(chain.clone())
                };
                let lid = self.ensure_lens(lens_kind, ty.clone());
                cap_env.insert(name.to_owned(), HandlerBinding::StaticLens(lid));
            }
            ViewBinding::RowSlice {
                item_ts,
                idx_ts,
                arr_chain,
                ty,
                key_field,
                dirty_list_slot,
            } => {
                let lid = self.ensure_lens(
                    LensKind::ArrayRow {
                        array_path: arr_chain.clone(),
                        elem_type: ty.clone(),
                        key_field: key_field.clone(),
                        dirty_list_slot: *dirty_list_slot,
                    },
                    ty.clone(),
                );
                let hint_slot = slots.alloc_cap_num();
                mount_out.push_str(&format!(
                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {hint_slot}] = {idx_ts};\n"
                ));
                patch_out.push_str(&format!(
                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {hint_slot}] = {idx_ts};\n"
                ));

                let mut rk_num_slot = None;
                let mut rk_str_slot = None;
                match key_field {
                    Some((kname, false)) => {
                        let ks = slots.alloc_cap_num();
                        mount_out.push_str(&format!(
                            "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {ks}] = {item_ts}.{kname};\n"
                        ));
                        patch_out.push_str(&format!(
                            "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {ks}] = {item_ts}.{kname};\n"
                        ));
                        rk_num_slot = Some(ks);
                    }
                    Some((kname, true)) => {
                        let ks = slots.alloc_cap_str();
                        mount_out.push_str(&format!(
                            "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{inst_var}] + {ks}] = {item_ts}.{kname};\n"
                        ));
                        patch_out.push_str(&format!(
                            "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{inst_var}] + {ks}] = {item_ts}.{kname};\n"
                        ));
                        rk_str_slot = Some(ks);
                    }
                    None => {}
                }

                // Also capture scalar fields of `item` referenced inside handler args (`remove(m, item.id)`)!
                let mut field_caps = BTreeMap::new();
                if let ModelType::Struct(sid) = ty {
                    let sfields = self.layout.structs[*sid].fields.clone();
                    for sf in sfields {
                        if sf.ty.is_scalar_or_string() {
                            if matches!(sf.ty, ModelType::String | ModelType::StringEnum(_)) {
                                let fs = slots.alloc_cap_str();
                                mount_out.push_str(&format!(
                                    "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{inst_var}] + {fs}] = {item_ts}.{};\n",
                                    sf.name
                                ));
                                patch_out.push_str(&format!(
                                    "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{inst_var}] + {fs}] = {item_ts}.{};\n",
                                    sf.name
                                ));
                                field_caps.insert(sf.name, (fs, true));
                            } else {
                                let fs = slots.alloc_cap_num();
                                let conv = if sf.ty == ModelType::Boolean {
                                    format!("({item_ts}.{} ? 1 : 0)", sf.name)
                                } else {
                                    format!("+({item_ts}.{})", sf.name)
                                };
                                mount_out.push_str(&format!(
                                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {fs}] = {conv};\n"
                                ));
                                patch_out.push_str(&format!(
                                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {fs}] = {conv};\n"
                                ));
                                field_caps.insert(sf.name, (fs, false));
                            }
                        }
                    }
                }

                cap_env.insert(
                    name.to_owned(),
                    HandlerBinding::RowLens {
                        lens_id: lid,
                        hint_slot,
                        rk_num_slot,
                        rk_str_slot,
                        field_caps,
                    },
                );
            }
            ViewBinding::ScalarExpr { expr_ts, is_string } => {
                if *is_string {
                    let cs = slots.alloc_cap_str();
                    mount_out.push_str(&format!(
                        "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{inst_var}] + {cs}] = \"\" + ({expr_ts});\n"
                    ));
                    patch_out.push_str(&format!(
                        "{pad}__PUI_CAP_STR[__PUI_INST_CSB[{inst_var}] + {cs}] = \"\" + ({expr_ts});\n"
                    ));
                    cap_env.insert(name.to_owned(), HandlerBinding::CapStr(cs));
                } else {
                    let cn = slots.alloc_cap_num();
                    mount_out.push_str(&format!(
                        "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {cn}] = +({expr_ts});\n"
                    ));
                    patch_out.push_str(&format!(
                        "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {cn}] = +({expr_ts});\n"
                    ));
                    cap_env.insert(name.to_owned(), HandlerBinding::CapNum(cn));
                }
            }
            ViewBinding::LocalObj { fields, .. } => {
                cap_env.insert(name.to_owned(), HandlerBinding::LocalObj(fields.clone()));
            }
            ViewBinding::HandlerProp { hid_ts, cinst_ts } => {
                let hs = slots.alloc_cap_num();
                let cs = slots.alloc_cap_num();
                mount_out.push_str(&format!(
                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {hs}] = {hid_ts};\n{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {cs}] = {cinst_ts};\n"
                ));
                patch_out.push_str(&format!(
                    "{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {hs}] = {hid_ts};\n{pad}__PUI_CAP_NUM[__PUI_INST_CNB[{inst_var}] + {cs}] = {cinst_ts};\n"
                ));
                cap_env.insert(name.to_owned(), HandlerBinding::CapHandlerProp(hs, cs));
            }
            ViewBinding::PropsObject(pmap) => {
                let mut sub = BTreeMap::new();
                for (pk, pv) in pmap {
                    self.capture_view_binding_for_handler(
                        pk, pv, slots, inst_var, &mut sub, mount_out, patch_out, pad,
                    );
                }
                cap_env.insert(name.to_owned(), HandlerBinding::PropsMap(sub));
            }
            ViewBinding::SlotProp(_) | ViewBinding::FoundArrayRow { .. } => {}
        }
    }

    fn emit_handler_block(
        &mut self,
        mod_id: ModuleId,
        stmts: &[UiStmt],
        cap_env: &BTreeMap<String, HandlerBinding>,
        h_locals: &mut BTreeMap<String, String>,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        for st in stmts {
            match st {
                UiStmt::Block(bs, _) => {
                    self.emit_handler_block(mod_id, bs, cap_env, h_locals, out, indent);
                }
                UiStmt::Var { kind, decls, .. } => {
                    let kw = if *kind == VarDeclKind::Const {
                        "const"
                    } else {
                        "let"
                    };
                    for d in decls {
                        if let UiBindingPattern::Ident(n, _) = &d.pattern
                            && let Some(init) = &d.init
                        {
                            let rhs =
                                self.emit_handler_scalar_expr(mod_id, init, cap_env, h_locals);
                            let safe = format!("__hl_{}", sanitize_ident(n));
                            out.push_str(&format!("{pad}{kw} {safe} = {rhs};\n"));
                            h_locals.insert(n.clone(), safe);
                        }
                    }
                }
                UiStmt::Expr(e, _) => {
                    self.emit_handler_action_expr(mod_id, e, cap_env, h_locals, out, indent);
                }
                UiStmt::Return(opt, _) => {
                    if let Some(e) = opt {
                        self.emit_handler_action_expr(mod_id, e, cap_env, h_locals, out, indent);
                    }
                    out.push_str(&format!("{pad}return;\n"));
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    let cs = self.emit_handler_scalar_expr(mod_id, cond, cap_env, h_locals);
                    let mut tb = String::new();
                    self.emit_handler_block(
                        mod_id,
                        std::slice::from_ref(then_branch),
                        cap_env,
                        &mut h_locals.clone(),
                        &mut tb,
                        indent + 2,
                    );
                    out.push_str(&format!("{pad}if ({cs}) {{\n{tb}{pad}}}"));
                    if let Some(el) = else_branch {
                        let mut eb = String::new();
                        self.emit_handler_block(
                            mod_id,
                            std::slice::from_ref(el),
                            cap_env,
                            &mut h_locals.clone(),
                            &mut eb,
                            indent + 2,
                        );
                        out.push_str(&format!(" else {{\n{eb}{pad}}}"));
                    }
                    out.push('\n');
                }
                _ => {}
            }
        }
    }

    fn emit_handler_action_expr(
        &mut self,
        mod_id: ModuleId,
        expr: &UiExpr,
        cap_env: &BTreeMap<String, HandlerBinding>,
        h_locals: &BTreeMap<String, String>,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        match expr.peel_parens() {
            // 1. Transaction dispatch `toggle(item)` / `add(m, title)`!
            UiExpr::Call { callee, args, .. } => {
                if let Some(ResolvedSymbol::Tx(tid)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    let tx_id = self.prog.txs[tid].tx_id;
                    let (lens_ts, rkn_ts, rks_ts, rh_ts) =
                        if let Some(UiCallArg::Expr(a0)) = args.first() {
                            self.resolve_handler_target_lens_exprs(a0, cap_env)
                        } else {
                            (
                                "0".to_owned(),
                                "0".to_owned(),
                                "\"\"".to_owned(),
                                "-1".to_owned(),
                            )
                        };
                    let (nums_arr, strs_arr) = self.pack_tx_call_queue_args(
                        mod_id,
                        tid,
                        &args[1.min(args.len())..],
                        cap_env,
                        h_locals,
                        out,
                        indent,
                    );
                    out.push_str(&format!(
                        "{pad}__pui_q_push({tx_id}, {lens_ts}, {rkn_ts}, {rks_ts}, {rh_ts}, {nums_arr}, {strs_arr});\n"
                    ));
                    return;
                }

                // 2. Handler-prop invocation `props.onRemove(...)` / `onRemove(...)`!
                if let Some((hs, cs)) = resolve_cap_handler_prop(callee, cap_env) {
                    let mut ev0 = "0".to_owned();
                    let mut ev1 = "0".to_owned();
                    if let Some(UiCallArg::Expr(a0)) = args.first() {
                        ev0 = self.emit_handler_scalar_expr(mod_id, a0, cap_env, h_locals);
                    }
                    if let Some(UiCallArg::Expr(a1)) = args.get(1) {
                        ev1 = self.emit_handler_scalar_expr(mod_id, a1, cap_env, h_locals);
                    }
                    out.push_str(&format!(
                        "{pad}__pui_invokeHandler(__PUI_CAP_NUM[__cnb + {hs}], __PUI_CAP_NUM[__cnb + {cs}], {ev0}, {ev1});\n"
                    ));
                    return;
                }
            }
            // 3. `local({...})` field assignment `ui.open = !ui.open`, `ui.count += 1`
            UiExpr::Assign {
                op, target, value, ..
            } => {
                if let UiExpr::Member {
                    object,
                    prop,
                    optional: false,
                    ..
                } = target.peel_parens()
                    && let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && let Some(HandlerBinding::LocalObj(fmap)) = cap_env.get(obj_n)
                    && let Some(&(slot, kind)) = fmap.get(prop)
                {
                    let rhs = self.emit_handler_scalar_expr(mod_id, value, cap_env, h_locals);
                    match kind {
                        LocalFieldKind::String => {
                            let cur = format!("__PUI_LOC_STR[__lsb + {slot}]");
                            let next = match op.to_binary() {
                                Some(bop) => format!("({cur} {} ({rhs}))", bop.as_str()),
                                None => format!("(\"\" + ({rhs}))"),
                            };
                            out.push_str(&format!(
                                "{pad}{cur} = {next};\n{pad}__pui_local_dirty = 1;\n"
                            ));
                        }
                        LocalFieldKind::Boolean => {
                            out.push_str(&format!(
                                "{pad}__PUI_LOC_NUM[__lnb + {slot}] = ({rhs}) ? 1 : 0;\n{pad}__pui_local_dirty = 1;\n"
                            ));
                        }
                        LocalFieldKind::Number => {
                            let cur = format!("__PUI_LOC_NUM[__lnb + {slot}]");
                            let next = match op.to_binary() {
                                Some(bop) => format!("+({cur} {} ({rhs}))", bop.as_str()),
                                None => format!("+({rhs})"),
                            };
                            out.push_str(&format!(
                                "{pad}{cur} = {next};\n{pad}__pui_local_dirty = 1;\n"
                            ));
                        }
                    }
                    return;
                }
                if let UiExpr::Ident(vn, _) = target.peel_parens()
                    && let Some(local_v) = h_locals.get(vn)
                {
                    let rhs = self.emit_handler_scalar_expr(mod_id, value, cap_env, h_locals);
                    out.push_str(&format!("{pad}{local_v} {} {rhs};\n", op.as_str()));
                    return;
                }
            }
            UiExpr::Update {
                op, expr: target, ..
            } => {
                if let UiExpr::Member {
                    object,
                    prop,
                    optional: false,
                    ..
                } = target.peel_parens()
                    && let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && let Some(HandlerBinding::LocalObj(fmap)) = cap_env.get(obj_n)
                    && let Some(&(slot, LocalFieldKind::Number)) = fmap.get(prop)
                {
                    let delta = if *op == UpdateOp::Inc { "+ 1" } else { "- 1" };
                    out.push_str(&format!(
                        "{pad}__PUI_LOC_NUM[__lnb + {slot}] = __PUI_LOC_NUM[__lnb + {slot}] {delta};\n{pad}__pui_local_dirty = 1;\n"
                    ));
                    return;
                }
            }
            _ => {}
        }
        let s = self.emit_handler_scalar_expr(mod_id, expr, cap_env, h_locals);
        out.push_str(&format!("{pad}{s};\n"));
    }

    #[allow(clippy::too_many_arguments)]
    fn pack_tx_call_queue_args(
        &mut self,
        mod_id: ModuleId,
        tid: usize,
        call_args: &[UiCallArg],
        cap_env: &BTreeMap<String, HandlerBinding>,
        h_locals: &BTreeMap<String, String>,
        out: &mut String,
        indent: usize,
    ) -> (String, String) {
        let pad = " ".repeat(indent);
        let arg_params = self.prog.txs[tid].arg_params.clone();
        let tx_mod = self.prog.txs[tid].module_id;
        let mut nums = Vec::new();
        let mut strs = Vec::new();

        for (ai, p) in arg_params.iter().enumerate() {
            let Some(UiCallArg::Expr(ce)) = call_args.get(ai) else {
                break;
            };
            let shape =
                p.ty.as_ref()
                    .and_then(|t| classify_flat_arg_type(self.prog, tx_mod, t));
            match shape {
                Some(FlatArgShape::Record(fields)) => {
                    let uid = self.fresh_uid();
                    // Support object literal directly without even allocating a temporary object!
                    if let UiExpr::Object(oprops, _) = ce.peel_parens() {
                        for (fname, fkind) in fields {
                            let val_e = oprops.iter().find_map(|op| match op {
                                UiObjProp::KeyVal { key, value, .. } if *key == fname => {
                                    Some(value)
                                }
                                _ => None,
                            });
                            let vts = val_e.map_or_else(
                                || "0".to_owned(),
                                |ve| self.emit_handler_scalar_expr(mod_id, ve, cap_env, h_locals),
                            );
                            push_flat_scalar_queue_slot(&vts, fkind, &mut nums, &mut strs);
                        }
                    } else {
                        let rtmp = format!("__hrec_{uid}");
                        let rts = self.emit_handler_scalar_expr(mod_id, ce, cap_env, h_locals);
                        out.push_str(&format!("{pad}const {rtmp} = {rts};\n"));
                        for (fname, fkind) in fields {
                            let fts = if let Some((p1, p2)) = fname.split_once('.') {
                                let def = match fkind {
                                    FlatScalarKind::String => "\"\"",
                                    FlatScalarKind::NullableString => "null",
                                    _ => "0",
                                };
                                format!("({rtmp}.{p1} != null ? {rtmp}.{p1}.{p2} : {def})")
                            } else {
                                format!("{rtmp}.{fname}")
                            };
                            push_flat_scalar_queue_slot(&fts, fkind, &mut nums, &mut strs);
                        }
                    }
                }
                Some(FlatArgShape::Number) => {
                    let vts = self.emit_handler_scalar_expr(mod_id, ce, cap_env, h_locals);
                    push_flat_scalar_queue_slot(&vts, FlatScalarKind::Number, &mut nums, &mut strs);
                }
                Some(FlatArgShape::Boolean) => {
                    let vts = self.emit_handler_scalar_expr(mod_id, ce, cap_env, h_locals);
                    push_flat_scalar_queue_slot(
                        &vts,
                        FlatScalarKind::Boolean,
                        &mut nums,
                        &mut strs,
                    );
                }
                Some(FlatArgShape::String) => {
                    let vts = self.emit_handler_scalar_expr(mod_id, ce, cap_env, h_locals);
                    push_flat_scalar_queue_slot(&vts, FlatScalarKind::String, &mut nums, &mut strs);
                }
                None => {
                    let vts = self.emit_handler_scalar_expr(mod_id, ce, cap_env, h_locals);
                    nums.push(format!("+({vts})"));
                }
            }
        }
        (
            format!("[{}]", nums.join(", ")),
            format!("[{}]", strs.join(", ")),
        )
    }

    fn resolve_handler_target_lens_exprs(
        &mut self,
        target: &UiExpr,
        cap_env: &BTreeMap<String, HandlerBinding>,
    ) -> (String, String, String, String) {
        match target.peel_parens() {
            UiExpr::Ident(n, _) => match cap_env.get(n) {
                Some(HandlerBinding::StaticLens(lid)) => (
                    lid.to_string(),
                    "0".to_owned(),
                    "\"\"".to_owned(),
                    "-1".to_owned(),
                ),
                Some(HandlerBinding::RowLens {
                    lens_id,
                    hint_slot,
                    rk_num_slot,
                    rk_str_slot,
                    ..
                }) => {
                    let rkn = rk_num_slot
                        .map_or_else(|| "0".to_owned(), |s| format!("__PUI_CAP_NUM[__cnb + {s}]"));
                    let rks = rk_str_slot.map_or_else(
                        || "\"\"".to_owned(),
                        |s| format!("__PUI_CAP_STR[__csb + {s}]"),
                    );
                    let rh = format!("__PUI_CAP_NUM[__cnb + {hint_slot}]");
                    (lens_id.to_string(), rkn, rks, rh)
                }
                _ => (
                    "0".to_owned(),
                    "0".to_owned(),
                    "\"\"".to_owned(),
                    "-1".to_owned(),
                ),
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                // `props.slice` or `m.clock`!
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(HandlerBinding::PropsMap(pm)) = cap_env.get(on)
                    && let Some(hb) = pm.get(prop)
                {
                    let mut single = BTreeMap::new();
                    single.insert(prop.clone(), hb.clone());
                    let id_e = UiExpr::Ident(prop.clone(), target.span());
                    return self.resolve_handler_target_lens_exprs(&id_e, &single);
                }
                // Sub-path on root `m.clock`!
                let mut chain = Vec::new();
                let mut cur = target.peel_parens();
                while let UiExpr::Member {
                    object: o,
                    prop: p,
                    optional: false,
                    ..
                } = cur
                {
                    chain.push(p.clone());
                    cur = o.peel_parens();
                }
                chain.reverse();
                if let UiExpr::Ident(root_n, _) = cur
                    && let Some(HandlerBinding::StaticLens(base_lid)) = cap_env.get(root_n)
                    && let Some(base_lens) = self.lenses.get(*base_lid as usize).cloned()
                {
                    let mut full_chain = match base_lens.kind {
                        LensKind::Root => Vec::new(),
                        LensKind::StructPath(c) => c,
                        LensKind::ArrayRow { .. } => Vec::new(),
                    };
                    full_chain.extend(chain);
                    if let Some(root_ty) = self.layout.root_type.clone()
                        && let Some(sub_ty) = self.layout.resolve_field_chain(&root_ty, &full_chain)
                    {
                        let lid = self.ensure_lens(LensKind::StructPath(full_chain), sub_ty);
                        return (
                            lid.to_string(),
                            "0".to_owned(),
                            "\"\"".to_owned(),
                            "-1".to_owned(),
                        );
                    }
                }
                (
                    "0".to_owned(),
                    "0".to_owned(),
                    "\"\"".to_owned(),
                    "-1".to_owned(),
                )
            }
            _ => (
                "0".to_owned(),
                "0".to_owned(),
                "\"\"".to_owned(),
                "-1".to_owned(),
            ),
        }
    }

    fn emit_handler_scalar_expr(
        &self,
        mod_id: ModuleId,
        expr: &UiExpr,
        cap_env: &BTreeMap<String, HandlerBinding>,
        h_locals: &BTreeMap<String, String>,
    ) -> String {
        match expr.peel_parens() {
            UiExpr::Null(_) => "null".to_owned(),
            UiExpr::Undefined(_) => "undefined".to_owned(),
            UiExpr::Bool(b, _) => b.to_string(),
            UiExpr::Number(_, raw, _) => raw.clone(),
            UiExpr::String(s, _) => quote_js_str(s),
            UiExpr::Ident(n, _) => {
                if let Some(lv) = h_locals.get(n) {
                    return lv.clone();
                }
                match cap_env.get(n) {
                    Some(HandlerBinding::EventArg(ev)) => ev.clone(),
                    Some(HandlerBinding::CapNum(s)) => format!("__PUI_CAP_NUM[__cnb + {s}]"),
                    Some(HandlerBinding::CapStr(s)) => format!("__PUI_CAP_STR[__csb + {s}]"),
                    _ => match self.prog.resolve_value(mod_id, n) {
                        Some(ResolvedSymbol::Const(cid)) => {
                            self.prog.consts[cid].mangled_name.clone()
                        }
                        Some(ResolvedSymbol::Helper(hid)) => {
                            self.prog.helpers[hid].mangled_name.clone()
                        }
                        _ => n.clone(),
                    },
                }
            }
            UiExpr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens() {
                    if let Some(HandlerBinding::LocalObj(fmap)) = cap_env.get(on)
                        && let Some(&(slot, kind)) = fmap.get(prop)
                    {
                        return match kind {
                            LocalFieldKind::String => format!("__PUI_LOC_STR[__lsb + {slot}]"),
                            LocalFieldKind::Boolean => {
                                format!("(__PUI_LOC_NUM[__lnb + {slot}] !== 0)")
                            }
                            LocalFieldKind::Number => format!("__PUI_LOC_NUM[__lnb + {slot}]"),
                        };
                    }
                    if let Some(HandlerBinding::RowLens { field_caps, .. }) = cap_env.get(on)
                        && let Some(&(slot, is_str)) = field_caps.get(prop)
                    {
                        return if is_str {
                            format!("__PUI_CAP_STR[__csb + {slot}]")
                        } else {
                            format!("__PUI_CAP_NUM[__cnb + {slot}]")
                        };
                    }
                    if let Some(HandlerBinding::PropsMap(pm)) = cap_env.get(on) {
                        match pm.get(prop) {
                            Some(HandlerBinding::CapNum(s)) => {
                                return format!("__PUI_CAP_NUM[__cnb + {s}]");
                            }
                            Some(HandlerBinding::CapStr(s)) => {
                                return format!("__PUI_CAP_STR[__csb + {s}]");
                            }
                            _ => {}
                        }
                    }
                    if let Some(cv) = self.prog.lookup_const_enum_member(mod_id, on, prop) {
                        return match cv {
                            crate::engine::compiler::ui::ast::ConstEnumValue::Int(i) => {
                                i.to_string()
                            }
                            crate::engine::compiler::ui::ast::ConstEnumValue::Float(f) => {
                                f.to_string()
                            }
                            crate::engine::compiler::ui::ast::ConstEnumValue::Str(s) => {
                                quote_js_str(s)
                            }
                        };
                    }
                }
                let os = self.emit_handler_scalar_expr(mod_id, object, cap_env, h_locals);
                let dot = if *optional { "?." } else { "." };
                format!("{os}{dot}{prop}")
            }
            UiExpr::Unary {
                op, expr: inner, ..
            } => format!(
                "({}{})",
                op.as_str(),
                self.emit_handler_scalar_expr(mod_id, inner, cap_env, h_locals)
            ),
            UiExpr::Binary {
                op, left, right, ..
            } => format!(
                "({} {} {})",
                self.emit_handler_scalar_expr(mod_id, left, cap_env, h_locals),
                op.as_str(),
                self.emit_handler_scalar_expr(mod_id, right, cap_env, h_locals)
            ),
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => format!(
                "({} ? {} : {})",
                self.emit_handler_scalar_expr(mod_id, cond, cap_env, h_locals),
                self.emit_handler_scalar_expr(mod_id, then_expr, cap_env, h_locals),
                self.emit_handler_scalar_expr(mod_id, else_expr, cap_env, h_locals)
            ),
            UiExpr::Call { callee, args, .. } => {
                let cs = self.emit_handler_scalar_expr(mod_id, callee, cap_env, h_locals);
                let as_: Vec<String> = args
                    .iter()
                    .filter_map(|a| match a {
                        UiCallArg::Expr(e) => {
                            Some(self.emit_handler_scalar_expr(mod_id, e, cap_env, h_locals))
                        }
                        UiCallArg::Spread(_, _) => None,
                    })
                    .collect();
                format!("{cs}({})", as_.join(", "))
            }
            UiExpr::Template { head, parts, .. } => {
                let mut out = String::from("`");
                push_tpl_escaped(&mut out, head);
                for (pe, tail) in parts {
                    out.push_str("${");
                    out.push_str(&self.emit_handler_scalar_expr(mod_id, pe, cap_env, h_locals));
                    out.push('}');
                    push_tpl_escaped(&mut out, tail);
                }
                out.push('`');
                out
            }
            _ => "0".to_owned(),
        }
    }

    fn emit_handler_dispatcher(&self) -> String {
        let mut out = String::from(
            "function __pui_invokeHandler(__hid: number, __cinst: number, __ev0: any, __ev1: any): void {\n  if (__hid <= 0) return;\n  const __cnb = __PUI_INST_CNB[__cinst], __csb = __PUI_INST_CSB[__cinst], __lnb = __PUI_INST_LNB[__cinst], __lsb = __PUI_INST_LSB[__cinst];\n",
        );
        for (i, hc) in self.handler_cases.iter().enumerate() {
            let kw = if i == 0 { "if" } else { "else if" };
            out.push_str(&format!(
                "  {kw} (__hid === {}) {{\n{}  }}\n",
                hc.handler_id, hc.body_ts
            ));
        }
        out.push_str("}\n");
        out
    }

    // ---- View Expression & Borrow-Only Array Combinator Emitter ----

    #[allow(clippy::too_many_lines)]
    fn emit_view_expr(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
        prelude_out: &mut String,
        indent: usize,
    ) -> String {
        let pad = " ".repeat(indent);
        match expr.peel_parens() {
            UiExpr::Null(_) => "null".to_owned(),
            UiExpr::Undefined(_) => "undefined".to_owned(),
            UiExpr::Bool(b, _) => b.to_string(),
            UiExpr::Number(_, raw, _) => raw.clone(),
            UiExpr::String(s, _) => quote_js_str(s),
            UiExpr::Template { head, parts, .. } => {
                let mut out = String::from("`");
                push_tpl_escaped(&mut out, head);
                for (pe, tail) in parts {
                    let ps = self.emit_view_expr(mod_id, env, pe, prelude_out, indent);
                    out.push_str("${");
                    out.push_str(&ps);
                    out.push('}');
                    push_tpl_escaped(&mut out, tail);
                }
                out.push('`');
                out
            }
            UiExpr::Ident(name, _) => {
                if let Some(vb) = env.get(name) {
                    return match vb {
                        ViewBinding::RootSlice { expr_ts, .. }
                        | ViewBinding::ScalarExpr { expr_ts, .. } => expr_ts.clone(),
                        ViewBinding::RowSlice { item_ts, .. } => item_ts.clone(),
                        ViewBinding::FoundArrayRow { idx_var, .. } => format!("({idx_var} >= 0)"),
                        _ => name.clone(),
                    };
                }
                match self.prog.resolve_value(mod_id, name) {
                    Some(ResolvedSymbol::Buffer(bid)) => {
                        self.prog.buffers[bid].mangled_name.clone()
                    }
                    Some(ResolvedSymbol::Const(cid)) => self.prog.consts[cid].mangled_name.clone(),
                    Some(ResolvedSymbol::Helper(hid)) => {
                        self.prog.helpers[hid].mangled_name.clone()
                    }
                    _ => name.clone(),
                }
            }
            UiExpr::Member {
                object,
                prop,
                optional,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens() {
                    if let Some(ViewBinding::PropsObject(pmap)) = env.get(on) {
                        return match pmap.get(prop) {
                            Some(
                                ViewBinding::RootSlice { expr_ts, .. }
                                | ViewBinding::ScalarExpr { expr_ts, .. },
                            ) => expr_ts.clone(),
                            Some(ViewBinding::RowSlice { item_ts, .. }) => item_ts.clone(),
                            Some(ViewBinding::FoundArrayRow { idx_var, .. }) => {
                                format!("({idx_var} >= 0)")
                            }
                            None => "undefined".to_owned(),
                            Some(_) => "0".to_owned(),
                        };
                    }
                    if let Some(ViewBinding::LocalObj { inst_var, fields }) = env.get(on)
                        && let Some(&(slot, kind)) = fields.get(prop)
                    {
                        return match kind {
                            LocalFieldKind::String => {
                                format!("__PUI_LOC_STR[__PUI_INST_LSB[{inst_var}] + {slot}]")
                            }
                            LocalFieldKind::Boolean => {
                                format!(
                                    "(__PUI_LOC_NUM[__PUI_INST_LNB[{inst_var}] + {slot}] !== 0)"
                                )
                            }
                            LocalFieldKind::Number => {
                                format!("__PUI_LOC_NUM[__PUI_INST_LNB[{inst_var}] + {slot}]")
                            }
                        };
                    }
                    if let Some(cv) = self.prog.lookup_const_enum_member(mod_id, on, prop) {
                        return match cv {
                            crate::engine::compiler::ui::ast::ConstEnumValue::Int(i) => {
                                i.to_string()
                            }
                            crate::engine::compiler::ui::ast::ConstEnumValue::Float(f) => {
                                f.to_string()
                            }
                            crate::engine::compiler::ui::ast::ConstEnumValue::Str(s) => {
                                quote_js_str(s)
                            }
                        };
                    }
                }
                if let Some(sym) = self.prog.resolve_member_symbol(mod_id, expr) {
                    match sym {
                        ResolvedSymbol::Buffer(bid) => {
                            return self.prog.buffers[bid].mangled_name.clone();
                        }
                        ResolvedSymbol::Const(cid) => {
                            return self.prog.consts[cid].mangled_name.clone();
                        }
                        ResolvedSymbol::Helper(hid) => {
                            return self.prog.helpers[hid].mangled_name.clone();
                        }
                        _ => {}
                    }
                }
                let os = self.emit_view_expr(mod_id, env, object, prelude_out, indent);
                let dot = if *optional { "?." } else { "." };
                format!("{os}{dot}{prop}")
            }
            UiExpr::Index {
                object,
                index,
                optional,
                ..
            } => {
                let os = self.emit_view_expr(mod_id, env, object, prelude_out, indent);
                let is = self.emit_view_expr(mod_id, env, index, prelude_out, indent);
                if *optional {
                    format!("{os}?.[{is}]")
                } else {
                    format!("{os}[{is}]")
                }
            }
            UiExpr::Unary {
                op, expr: inner, ..
            } => {
                let s = self.emit_view_expr(mod_id, env, inner, prelude_out, indent);
                format!("({}{s})", op.as_str())
            }
            UiExpr::Binary {
                op, left, right, ..
            } => {
                let l = self.emit_view_expr(mod_id, env, left, prelude_out, indent);
                let r = self.emit_view_expr(mod_id, env, right, prelude_out, indent);
                format!("({l} {} {r})", op.as_str())
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                let c = self.emit_view_expr(mod_id, env, cond, prelude_out, indent);
                let t = self.emit_view_expr(mod_id, env, then_expr, prelude_out, indent);
                let e = self.emit_view_expr(mod_id, env, else_expr, prelude_out, indent);
                format!("({c} ? {t} : {e})")
            }
            // Borrow-only combinators (`count`, `sum`, `min`, `max`, `encode`, and `arr.some/every/includes/indexOf/find/findIndex/reduce`)!
            UiExpr::Call {
                callee,
                args,
                optional,
                ..
            } => {
                // 1. Intrinsic combinators (`count`, `sum`, `min`, `max`, `encode`)
                if let Some(ResolvedSymbol::Intrinsic(ik)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    match ik {
                        IntrinsicKind::Count
                        | IntrinsicKind::Sum
                        | IntrinsicKind::Min
                        | IntrinsicKind::Max => {
                            if let Some(UiCallArg::Expr(arr_arg)) = args.first() {
                                return self.expand_intrinsic_combinator(
                                    mod_id,
                                    env,
                                    ik,
                                    arr_arg,
                                    args.get(1),
                                    prelude_out,
                                    indent,
                                );
                            }
                        }
                        IntrinsicKind::Encode => {
                            if let Some(UiCallArg::Expr(a0)) = args.first() {
                                let ats = self.emit_view_expr(mod_id, env, a0, prelude_out, indent);
                                if let Some(mty) = self.infer_view_model_type(mod_id, env, a0) {
                                    return inline_encode_expr(&ats, &mty, &self.layout.structs);
                                }
                                return format!("JSON.stringify({ats})");
                            }
                        }
                        _ => {}
                    }
                }

                // 2. Borrow-only array methods (`arr.some`, `arr.every`, `arr.includes`, `arr.indexOf`, `arr.find`, `arr.findIndex`, `arr.reduce`)
                if let UiExpr::Member {
                    object: arr_obj,
                    prop: method,
                    optional: false,
                    ..
                } = callee.peel_parens()
                    && matches!(
                        method.as_str(),
                        "some" | "every" | "includes" | "indexOf" | "find" | "findIndex" | "reduce"
                    )
                {
                    return self.expand_array_method_combinator(
                        mod_id,
                        env,
                        arr_obj,
                        method,
                        args,
                        prelude_out,
                        indent,
                    );
                }

                // 3. Regular helper / builtin function call!
                // Pre-bind non-first arguments to locals when arg0 is a `Focus` slice so `CallPerceus` (`BorrowCall`) ALWAYS fires!
                let cs = self.emit_view_expr(mod_id, env, callee, prelude_out, indent);
                let first_is_focus = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => self.try_resolve_slice_binding(mod_id, env, e),
                        UiCallArg::Spread(_, _) => None,
                    })
                    .is_some();

                let mut arg_strs = Vec::with_capacity(args.len());
                for (ai, a) in args.iter().enumerate() {
                    if let UiCallArg::Expr(ae) = a {
                        let as_ = self.emit_view_expr(mod_id, env, ae, prelude_out, indent);
                        if first_is_focus && ai > 0 {
                            let uid = self.fresh_uid();
                            let tmp = format!("__ca_{uid}");
                            prelude_out.push_str(&format!("{pad}const {tmp} = {as_};\n"));
                            arg_strs.push(tmp);
                        } else {
                            arg_strs.push(as_);
                        }
                    }
                }
                let call_op = if *optional { "?.(" } else { "(" };
                format!("{cs}{call_op}{})", arg_strs.join(", "))
            }
            UiExpr::Array(elems, _) => {
                let items: Vec<String> = elems
                    .iter()
                    .filter_map(|el| match el {
                        UiArrayElem::Expr(e) => {
                            Some(self.emit_view_expr(mod_id, env, e, prelude_out, indent))
                        }
                        _ => None,
                    })
                    .collect();
                format!("[{}]", items.join(", "))
            }
            _ => "0".to_owned(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_intrinsic_combinator(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        kind: IntrinsicKind,
        arr_arg: &UiExpr,
        fn_arg: Option<&UiCallArg>,
        prelude_out: &mut String,
        indent: usize,
    ) -> String {
        let pad = " ".repeat(indent);
        let uid = self.fresh_uid();
        let arr_ts = self.emit_view_expr(mod_id, env, arr_arg, prelude_out, indent);
        let res_var = format!("__comb_{uid}");
        let ivar = format!("__ca_i_{uid}");
        let elem_access = format!("{arr_ts}[{ivar}]");

        let elem_ty = self
            .infer_view_model_type(mod_id, env, arr_arg)
            .and_then(|t| match t {
                ModelType::Array(e) => Some(*e),
                _ => None,
            })
            .unwrap_or(ModelType::Number);

        let body_expr = match fn_arg {
            Some(UiCallArg::Expr(arrow)) => {
                self.inline_arrow_body_in_view(mod_id, env, arrow, &elem_access, &ivar, &elem_ty)
            }
            _ => match kind {
                IntrinsicKind::Count => "true".to_owned(),
                _ => elem_access,
            },
        };

        let init_val = match kind {
            IntrinsicKind::Count | IntrinsicKind::Sum => "0",
            IntrinsicKind::Min => "Infinity",
            IntrinsicKind::Max => "-Infinity",
            _ => "0",
        };
        let step_stmt = match kind {
            IntrinsicKind::Count => format!("if ({body_expr}) {res_var}++;"),
            IntrinsicKind::Sum => format!("{res_var} += +({body_expr});"),
            IntrinsicKind::Min => {
                format!("const __v = +({body_expr}); if (__v < {res_var}) {res_var} = __v;")
            }
            IntrinsicKind::Max => {
                format!("const __v = +({body_expr}); if (__v > {res_var}) {res_var} = __v;")
            }
            _ => String::new(),
        };

        prelude_out.push_str(&format!(
            "{pad}let {res_var} = {init_val};\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{\n{pad}  {step_stmt}\n{pad}}}\n"
        ));
        res_var
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_array_method_combinator(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        arr_obj: &UiExpr,
        method: &str,
        args: &[UiCallArg],
        prelude_out: &mut String,
        indent: usize,
    ) -> String {
        let pad = " ".repeat(indent);
        let uid = self.fresh_uid();
        let arr_ts = self.emit_view_expr(mod_id, env, arr_obj, prelude_out, indent);
        let res_var = format!("__am_{uid}");
        let ivar = format!("__am_i_{uid}");
        let elem_access = format!("{arr_ts}[{ivar}]");
        let elem_ty = self
            .infer_view_model_type(mod_id, env, arr_obj)
            .and_then(|t| match t {
                ModelType::Array(e) => Some(*e),
                _ => None,
            })
            .unwrap_or(ModelType::Number);

        match method {
            "some" => {
                let pred = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => Some(self.inline_arrow_body_in_view(
                            mod_id,
                            env,
                            e,
                            &elem_access,
                            &ivar,
                            &elem_ty,
                        )),
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| "false".to_owned());
                prelude_out.push_str(&format!(
                    "{pad}let {res_var} = false;\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({pred}) {{ {res_var} = true; break; }} }}\n"
                ));
            }
            "every" => {
                let pred = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => Some(self.inline_arrow_body_in_view(
                            mod_id,
                            env,
                            e,
                            &elem_access,
                            &ivar,
                            &elem_ty,
                        )),
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| "true".to_owned());
                prelude_out.push_str(&format!(
                    "{pad}let {res_var} = true;\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if (!({pred})) {{ {res_var} = false; break; }} }}\n"
                ));
            }
            "includes" => {
                let needle = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => {
                            Some(self.emit_view_expr(mod_id, env, e, prelude_out, indent))
                        }
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| "undefined".to_owned());
                prelude_out.push_str(&format!(
                    "{pad}let {res_var} = false;\n{pad}{{ const __nd = {needle}; for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({arr_ts}[{ivar}] === __nd) {{ {res_var} = true; break; }} }} }}\n"
                ));
            }
            "indexOf" => {
                let needle = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => {
                            Some(self.emit_view_expr(mod_id, env, e, prelude_out, indent))
                        }
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| "undefined".to_owned());
                prelude_out.push_str(&format!(
                    "{pad}let {res_var} = -1;\n{pad}{{ const __nd = {needle}; for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({arr_ts}[{ivar}] === __nd) {{ {res_var} = {ivar}; break; }} }} }}\n"
                ));
            }
            "findIndex" => {
                let pred = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => Some(self.inline_arrow_body_in_view(
                            mod_id,
                            env,
                            e,
                            &elem_access,
                            &ivar,
                            &elem_ty,
                        )),
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| "false".to_owned());
                prelude_out.push_str(&format!(
                    "{pad}let {res_var} = -1;\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({pred}) {{ {res_var} = {ivar}; break; }} }}\n"
                ));
            }
            "find" => {
                let pred = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => Some(self.inline_arrow_body_in_view(
                            mod_id,
                            env,
                            e,
                            &elem_access,
                            &ivar,
                            &elem_ty,
                        )),
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| "false".to_owned());
                prelude_out.push_str(&format!(
                    "{pad}let {res_var} = -1;\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ if ({pred}) {{ {res_var} = {ivar}; break; }} }}\n"
                ));
                return format!("({res_var} >= 0 ? {arr_ts}[{res_var}] : null)");
            }
            "reduce" => {
                let init_s = args
                    .get(1)
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => {
                            Some(self.emit_view_expr(mod_id, env, e, prelude_out, indent))
                        }
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| "0".to_owned());
                let step = args
                    .first()
                    .and_then(|a| match a {
                        UiCallArg::Expr(e) => Some(self.inline_reduce_arrow_in_view(
                            mod_id,
                            env,
                            e,
                            &res_var,
                            &elem_access,
                            &ivar,
                            &elem_ty,
                        )),
                        UiCallArg::Spread(_, _) => None,
                    })
                    .unwrap_or_else(|| res_var.clone());
                prelude_out.push_str(&format!(
                    "{pad}let {res_var} = {init_s};\n{pad}for (let {ivar} = 0; {ivar} < {arr_ts}.length; {ivar}++) {{ {res_var} = {step}; }}\n"
                ));
            }
            _ => {}
        }
        res_var
    }

    fn inline_arrow_body_in_view(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        arrow: &UiExpr,
        item_ts: &str,
        idx_ts: &str,
        elem_ty: &ModelType,
    ) -> String {
        let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
            return "false".to_owned();
        };
        let mut sub_env = env.clone();
        if let Some(p0) = params.first().and_then(UiParam::ident_name) {
            sub_env.insert(
                p0.to_owned(),
                ViewBinding::RootSlice {
                    expr_ts: item_ts.to_owned(),
                    chain: Vec::new(),
                    ty: elem_ty.clone(),
                },
            );
        }
        if let Some(p1) = params.get(1).and_then(UiParam::ident_name) {
            sub_env.insert(
                p1.to_owned(),
                ViewBinding::ScalarExpr {
                    expr_ts: idx_ts.to_owned(),
                    is_string: false,
                },
            );
        }
        let mut dummy = String::new();
        match body {
            UiArrowBody::Expr(e) => self.emit_view_expr(mod_id, &sub_env, e, &mut dummy, 0),
            UiArrowBody::Block(bs) => bs
                .iter()
                .find_map(|st| match st {
                    UiStmt::Return(Some(e), _) => {
                        Some(self.emit_view_expr(mod_id, &sub_env, e, &mut dummy, 0))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| "false".to_owned()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn inline_reduce_arrow_in_view(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        arrow: &UiExpr,
        acc_ts: &str,
        item_ts: &str,
        idx_ts: &str,
        elem_ty: &ModelType,
    ) -> String {
        let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
            return acc_ts.to_owned();
        };
        let mut sub_env = env.clone();
        if let Some(p0) = params.first().and_then(UiParam::ident_name) {
            sub_env.insert(
                p0.to_owned(),
                ViewBinding::ScalarExpr {
                    expr_ts: acc_ts.to_owned(),
                    is_string: false,
                },
            );
        }
        if let Some(p1) = params.get(1).and_then(UiParam::ident_name) {
            sub_env.insert(
                p1.to_owned(),
                ViewBinding::RootSlice {
                    expr_ts: item_ts.to_owned(),
                    chain: Vec::new(),
                    ty: elem_ty.clone(),
                },
            );
        }
        if let Some(p2) = params.get(2).and_then(UiParam::ident_name) {
            sub_env.insert(
                p2.to_owned(),
                ViewBinding::ScalarExpr {
                    expr_ts: idx_ts.to_owned(),
                    is_string: false,
                },
            );
        }
        let mut dummy = String::new();
        match body {
            UiArrowBody::Expr(e) => self.emit_view_expr(mod_id, &sub_env, e, &mut dummy, 0),
            UiArrowBody::Block(bs) => bs
                .iter()
                .find_map(|st| match st {
                    UiStmt::Return(Some(e), _) => {
                        Some(self.emit_view_expr(mod_id, &sub_env, e, &mut dummy, 0))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| acc_ts.to_owned()),
        }
    }

    fn emit_class_branch_select(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        pairs: &[(Vec<ClassCondTerm>, i32)],
        indent: usize,
    ) -> (String, String) {
        let mut prelude = String::new();
        if pairs.is_empty() {
            return (prelude, "-1".to_owned());
        }
        let mut expr_s = "-1".to_owned();
        for (conds, sid) in pairs.iter().rev() {
            if conds.is_empty() {
                expr_s = sid.to_string();
            } else {
                let mut terms = Vec::with_capacity(conds.len());
                for ct in conds {
                    let ts = self.emit_view_expr(mod_id, env, &ct.expr, &mut prelude, indent);
                    if ct.negated {
                        terms.push(format!("!({ts})"));
                    } else {
                        terms.push(format!("Boolean({ts})"));
                    }
                }
                expr_s = format!("(({}) ? {sid} : {expr_s})", terms.join(" && "));
            }
        }
        (prelude, expr_s)
    }

    fn emit_image_expr(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
        prelude_out: &mut String,
        indent: usize,
    ) -> String {
        if let UiExpr::String(s, _) = expr.peel_parens() {
            return self.styles.intern_image_resource(s).to_string();
        }
        let v = self.emit_view_expr(mod_id, env, expr, prelude_out, indent);
        format!("+({v})")
    }

    fn resolve_list_array_source(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        each_e: &UiExpr,
    ) -> (String, Vec<String>, ModelType) {
        let mut dummy = String::new();
        let arr_ts = self.emit_view_expr(mod_id, env, each_e, &mut dummy, 0);
        if let Some((chain, ModelType::Array(elem))) =
            self.extract_root_chain_and_type(mod_id, env, each_e)
        {
            return (arr_ts, chain, *elem);
        }
        let elem = self
            .infer_view_model_type(mod_id, env, each_e)
            .and_then(|t| match t {
                ModelType::Array(e) => Some(*e),
                _ => None,
            })
            .unwrap_or(ModelType::Number);
        (arr_ts, Vec::new(), elem)
    }

    fn extract_root_chain_and_type(
        &self,
        _mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
    ) -> Option<(Vec<String>, ModelType)> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => match env.get(n)? {
                ViewBinding::RootSlice { chain, ty, .. } => Some((chain.clone(), ty.clone())),
                _ => None,
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if let UiExpr::Ident(on, _) = object.peel_parens()
                    && let Some(ViewBinding::PropsObject(pmap)) = env.get(on)
                    && let Some(ViewBinding::RootSlice { chain, ty, .. }) = pmap.get(prop)
                {
                    return Some((chain.clone(), ty.clone()));
                }
                let (mut base_chain, base_ty) =
                    self.extract_root_chain_and_type(_mod_id, env, object)?;
                let fty = self.layout.resolve_single_field(&base_ty, prop)?;
                base_chain.push(prop.clone());
                Some((base_chain, fty))
            }
            _ => None,
        }
    }

    fn infer_view_model_type(
        &self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
    ) -> Option<ModelType> {
        if let Some((_, ty)) = self.extract_root_chain_and_type(mod_id, env, expr) {
            return Some(ty);
        }
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => match env.get(n)? {
                ViewBinding::RowSlice { ty, .. } => Some(ty.clone()),
                ViewBinding::ScalarExpr {
                    is_string: true, ..
                } => Some(ModelType::String),
                _ => None,
            },
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                let oty = self.infer_view_model_type(mod_id, env, object)?;
                self.layout.resolve_single_field(&oty, prop)
            }
            _ => None,
        }
    }

    fn infer_expr_is_string(
        &self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
    ) -> bool {
        if matches!(
            expr.peel_parens(),
            UiExpr::String(_, _) | UiExpr::Template { .. }
        ) {
            return true;
        }
        match self.infer_view_model_type(mod_id, env, expr) {
            Some(ModelType::String | ModelType::StringEnum(_)) => true,
            Some(ModelType::Nullable(inner)) => {
                matches!(*inner, ModelType::String | ModelType::StringEnum(_))
            }
            _ => false,
        }
    }

    fn emit_inline_arrow_1_or_2(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        arrow_opt: Option<&UiExpr>,
        p0_ts: &str,
        p1_ts: &str,
        fallback: Option<String>,
    ) -> String {
        if let Some(arrow) = arrow_opt {
            return self.inline_arrow_body_in_view(
                mod_id,
                env,
                arrow,
                p0_ts,
                p1_ts,
                &ModelType::Number,
            );
        }
        fallback.unwrap_or_else(|| p1_ts.to_owned())
    }

    fn emit_inline_arrow_for_reconcile(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        arrow: &UiExpr,
        p0_ts: &str,
        p1_ts: &str,
    ) -> String {
        let mut rec_env = env.clone();
        for val in rec_env.values_mut() {
            if let ViewBinding::RootSlice { chain, ty, .. } = val {
                let expr_ts = if chain.is_empty() {
                    "__rm".to_owned()
                } else {
                    format!("__rm.{}", chain.join("."))
                };
                *val = ViewBinding::RootSlice {
                    expr_ts,
                    chain: chain.clone(),
                    ty: ty.clone(),
                };
            }
        }
        self.inline_arrow_body_in_view(mod_id, &rec_env, arrow, p0_ts, p1_ts, &ModelType::Number)
    }

    fn emit_inline_arrow_2_for_reconcile(
        &mut self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        arrow: &UiExpr,
        a_ts: &str,
        b_ts: &str,
    ) -> String {
        let mut rec_env = env.clone();
        for val in rec_env.values_mut() {
            if let ViewBinding::RootSlice { chain, ty, .. } = val {
                let expr_ts = if chain.is_empty() {
                    "__rm".to_owned()
                } else {
                    format!("__rm.{}", chain.join("."))
                };
                *val = ViewBinding::RootSlice {
                    expr_ts,
                    chain: chain.clone(),
                    ty: ty.clone(),
                };
            }
        }
        let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
            return "0".to_owned();
        };
        if let Some(p0) = params.first().and_then(UiParam::ident_name) {
            rec_env.insert(
                p0.to_owned(),
                ViewBinding::RootSlice {
                    expr_ts: a_ts.to_owned(),
                    chain: Vec::new(),
                    ty: ModelType::Number,
                },
            );
        }
        if let Some(p1) = params.get(1).and_then(UiParam::ident_name) {
            rec_env.insert(
                p1.to_owned(),
                ViewBinding::RootSlice {
                    expr_ts: b_ts.to_owned(),
                    chain: Vec::new(),
                    ty: ModelType::Number,
                },
            );
        }
        let mut dummy = String::new();
        match body {
            UiArrowBody::Expr(e) => self.emit_view_expr(mod_id, &rec_env, e, &mut dummy, 0),
            UiArrowBody::Block(bs) => bs
                .iter()
                .find_map(|st| match st {
                    UiStmt::Return(Some(e), _) => {
                        Some(self.emit_view_expr(mod_id, &rec_env, e, &mut dummy, 0))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| "0".to_owned()),
        }
    }

    // ---- Dirty-Mask Gate Computation per Expression ----

    fn dirty_gate_for_expr(
        &self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
        domain_id: usize,
    ) -> String {
        // If expression reads `local({...})` state or derived local scalar `__vl_*`, include `__pui_local_dirty !== 0` or run when dirty!
        if expr_reads_local_or_derived_scalar(env, expr) {
            return "true".to_owned();
        }
        let mut paths = BTreeSet::new();
        if domain_id == 0 {
            self.collect_root_reads_in_expr(mod_id, env, expr, &mut paths);
        } else {
            self.collect_row_reads_in_expr(mod_id, env, expr, &mut paths);
        }
        let Some(dom_plan) = self.dirty.domains.get(domain_id) else {
            return "true".to_owned();
        };
        if paths.is_empty() {
            return "true".to_owned();
        }
        let mask: DirtyMask = dom_plan.read_mask_for(&paths);
        if mask.is_zero() {
            "true".to_owned()
        } else {
            mask.ts_test_expr("__d")
        }
    }

    fn collect_root_reads_in_expr(
        &self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
        out: &mut BTreeSet<ModelPath>,
    ) {
        if let Some((chain, ty)) = self.extract_root_chain_and_type(mod_id, env, expr) {
            if matches!(ty, ModelType::Array(_)) {
                out.insert(ModelPath::ArrayStructure(chain.clone()));
                out.insert(ModelPath::ArrayElements(chain));
            } else {
                out.insert(ModelPath::Field(chain));
            }
            return;
        }
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => {
                if let Some(ResolvedSymbol::Buffer(bid)) = self.prog.resolve_value(mod_id, n) {
                    out.insert(ModelPath::Buffer(self.prog.buffers[bid].buffer_id));
                }
            }
            UiExpr::Member {
                object,
                prop,
                optional: false,
                ..
            } => {
                if prop == "length"
                    && let Some((chain, ModelType::Array(_))) =
                        self.extract_root_chain_and_type(mod_id, env, object)
                {
                    out.insert(ModelPath::ArrayStructure(chain));
                    return;
                }
                self.collect_root_reads_in_expr(mod_id, env, object, out);
            }
            UiExpr::Index { object, index, .. } => {
                if let Some((chain, ModelType::Array(_))) =
                    self.extract_root_chain_and_type(mod_id, env, object)
                {
                    out.insert(ModelPath::ArrayElements(chain));
                } else {
                    self.collect_root_reads_in_expr(mod_id, env, object, out);
                }
                self.collect_root_reads_in_expr(mod_id, env, index, out);
            }
            UiExpr::Unary { expr: inner, .. } => {
                self.collect_root_reads_in_expr(mod_id, env, inner, out);
            }
            UiExpr::Binary { left, right, .. } => {
                self.collect_root_reads_in_expr(mod_id, env, left, out);
                self.collect_root_reads_in_expr(mod_id, env, right, out);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.collect_root_reads_in_expr(mod_id, env, cond, out);
                self.collect_root_reads_in_expr(mod_id, env, then_expr, out);
                self.collect_root_reads_in_expr(mod_id, env, else_expr, out);
            }
            UiExpr::Template { parts, .. } => {
                for (pe, _) in parts {
                    self.collect_root_reads_in_expr(mod_id, env, pe, out);
                }
            }
            UiExpr::Call { callee, args, .. } => {
                if let Some(ResolvedSymbol::Helper(hid)) =
                    self.prog.resolve_member_symbol(mod_id, callee)
                {
                    for &bid in &self.summaries.helpers[hid].buffer_reads {
                        out.insert(ModelPath::Buffer(bid));
                    }
                }
                self.collect_root_reads_in_expr(mod_id, env, callee, out);
                for a in args {
                    {
                        let (UiCallArg::Expr(ae) | UiCallArg::Spread(ae, _)) = a;
                        self.collect_root_reads_in_expr(mod_id, env, ae, out);
                    }
                }
            }
            UiExpr::Arrow { body, .. } => match body {
                UiArrowBody::Expr(be) => self.collect_root_reads_in_expr(mod_id, env, be, out),
                UiArrowBody::Block(bs) => {
                    for st in bs {
                        if let UiStmt::Return(Some(re), _) | UiStmt::Expr(re, _) = st {
                            self.collect_root_reads_in_expr(mod_id, env, re, out);
                        }
                    }
                }
            },
            _ => {}
        }
    }

    #[allow(clippy::only_used_in_recursion)]
    fn collect_row_reads_in_expr(
        &self,
        mod_id: ModuleId,
        env: &BTreeMap<String, ViewBinding>,
        expr: &UiExpr,
        out: &mut BTreeSet<ModelPath>,
    ) {
        if let Some(chain) = extract_row_field_chain(env, expr) {
            out.insert(ModelPath::Field(chain));
            return;
        }
        match expr.peel_parens() {
            UiExpr::Unary { expr: inner, .. } => {
                self.collect_row_reads_in_expr(mod_id, env, inner, out);
            }
            UiExpr::Binary { left, right, .. } => {
                self.collect_row_reads_in_expr(mod_id, env, left, out);
                self.collect_row_reads_in_expr(mod_id, env, right, out);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.collect_row_reads_in_expr(mod_id, env, cond, out);
                self.collect_row_reads_in_expr(mod_id, env, then_expr, out);
                self.collect_row_reads_in_expr(mod_id, env, else_expr, out);
            }
            UiExpr::Template { parts, .. } => {
                for (pe, _) in parts {
                    self.collect_row_reads_in_expr(mod_id, env, pe, out);
                }
            }
            UiExpr::Call { callee, args, .. } => {
                self.collect_row_reads_in_expr(mod_id, env, callee, out);
                for a in args {
                    {
                        let (UiCallArg::Expr(ae) | UiCallArg::Spread(ae, _)) = a;
                        self.collect_row_reads_in_expr(mod_id, env, ae, out);
                    }
                }
            }
            _ => {}
        }
    }

    // ---- Subscription Compiler (`PUI610`, `PUI620`) ----

    fn compile_subscriptions(&mut self) -> String {
        let Some(root_ty) = self.layout.root_type.clone() else {
            return "function __pui_reconcile_subs(_m: any): void {}\n".to_owned();
        };
        let root_ts = root_ty.ts_type_str(&self.layout.structs);
        let Some(app) = self.prog.app.clone() else {
            return format!(
                "function __pui_reconcile_subs(m: {root_ts}): void {{ if (m === null) return; }}\n"
            );
        };
        let Some(ResolvedSymbol::Helper(sub_hid)) = app.subscriptions_sym else {
            return format!(
                "function __pui_reconcile_subs(m: {root_ts}): void {{ if (m === null) return; }}\n"
            );
        };

        let sub_fn = self.prog.helpers[sub_hid].clone();
        let m_param = sub_fn
            .params
            .first()
            .and_then(UiParam::ident_name)
            .unwrap_or("m")
            .to_owned();
        let sub_param = sub_fn
            .params
            .get(1)
            .and_then(UiParam::ident_name)
            .unwrap_or("sub")
            .to_owned();

        let mut env = BTreeMap::new();
        env.insert(
            m_param,
            ViewBinding::RootSlice {
                expr_ts: "m".to_owned(),
                chain: Vec::new(),
                ty: root_ty.clone(),
            },
        );

        let mut body_ts = String::new();
        self.emit_sub_stmts(
            sub_fn.module_id,
            &sub_param,
            &sub_fn.body,
            &mut env,
            false,
            &mut body_ts,
            2,
        );

        if root_ty.is_non_scalar_heap() {
            self.ownership_obligations.push((
                "__pui_reconcile_subs".to_owned(),
                sub_fn.module_id,
                sub_fn.span,
                false,
            ));
        }

        format!(
            "function __pui_reconcile_subs(m: {root_ts}): void {{\n  if (m === null) return;\n  __pui_subBeginPass();\n{body_ts}  __pui_subEndPass();\n}}\n"
        )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn emit_sub_stmts(
        &mut self,
        mod_id: ModuleId,
        sub_param: &str,
        stmts: &[UiStmt],
        env: &mut BTreeMap<String, ViewBinding>,
        in_loop: bool,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        for st in stmts {
            match st {
                UiStmt::Block(bs, _) => {
                    let mut child_env = env.clone();
                    self.emit_sub_stmts(
                        mod_id,
                        sub_param,
                        bs,
                        &mut child_env,
                        in_loop,
                        out,
                        indent,
                    );
                }
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let UiBindingPattern::Ident(n, _) = &d.pattern
                            && let Some(init) = &d.init
                        {
                            if let Some(sb) = self.try_resolve_slice_binding(mod_id, env, init) {
                                env.insert(n.clone(), sb);
                            } else {
                                let mut pre = String::new();
                                let v = self.emit_view_expr(mod_id, env, init, &mut pre, indent);
                                out.push_str(&pre);
                                let uid = self.fresh_uid();
                                let lv = format!("__sl_{}_{uid}", sanitize_ident(n));
                                out.push_str(&format!("{pad}const {lv} = {v};\n"));
                                let is_str = self.infer_expr_is_string(mod_id, env, init);
                                env.insert(
                                    n.clone(),
                                    ViewBinding::ScalarExpr {
                                        expr_ts: lv,
                                        is_string: is_str,
                                    },
                                );
                            }
                        }
                    }
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    let mut pre = String::new();
                    let cs = self.emit_view_expr(mod_id, env, cond, &mut pre, indent);
                    out.push_str(&pre);
                    let mut tb = String::new();
                    let mut t_env = env.clone();
                    self.apply_condition_narrowing(&mut t_env, cond);
                    self.emit_sub_stmts(
                        mod_id,
                        sub_param,
                        std::slice::from_ref(then_branch),
                        &mut t_env,
                        in_loop,
                        &mut tb,
                        indent + 2,
                    );
                    out.push_str(&format!("{pad}if ({cs}) {{\n{tb}{pad}}}"));
                    if let Some(el) = else_branch {
                        let mut eb = String::new();
                        let mut e_env = env.clone();
                        self.emit_sub_stmts(
                            mod_id,
                            sub_param,
                            std::slice::from_ref(el),
                            &mut e_env,
                            in_loop,
                            &mut eb,
                            indent + 2,
                        );
                        out.push_str(&format!(" else {{\n{eb}{pad}}}"));
                    }
                    out.push('\n');
                }
                UiStmt::For {
                    init,
                    cond,
                    update,
                    body,
                    ..
                } => {
                    let mut l_env = env.clone();
                    let init_s = match init.as_deref() {
                        Some(UiForInit::Var { decls, .. }) => {
                            let mut ps = Vec::new();
                            for d in decls {
                                if let (UiBindingPattern::Ident(n, _), Some(ie)) =
                                    (&d.pattern, &d.init)
                                {
                                    let mut pre = String::new();
                                    let vs =
                                        self.emit_view_expr(mod_id, &l_env, ie, &mut pre, indent);
                                    out.push_str(&pre);
                                    l_env.insert(
                                        n.clone(),
                                        ViewBinding::ScalarExpr {
                                            expr_ts: n.clone(),
                                            is_string: false,
                                        },
                                    );
                                    ps.push(format!("{n} = {vs}"));
                                }
                            }
                            format!("let {}", ps.join(", "))
                        }
                        _ => String::new(),
                    };
                    let mut cpre = String::new();
                    let cond_s = cond.as_ref().map_or_else(String::new, |c| {
                        self.emit_view_expr(mod_id, &l_env, c, &mut cpre, indent)
                    });
                    let upd_s =
                        update
                            .as_ref()
                            .map_or_else(String::new, |u| match u.peel_parens() {
                                UiExpr::Update {
                                    op,
                                    prefix: _,
                                    expr: inner,
                                    ..
                                } => {
                                    let mut dp = String::new();
                                    let is = self.emit_view_expr(mod_id, &l_env, inner, &mut dp, 0);
                                    format!(
                                        "{is}{}",
                                        if *op == UpdateOp::Inc { "++" } else { "--" }
                                    )
                                }
                                _ => String::new(),
                            });
                    let mut lb = String::new();
                    self.emit_sub_stmts(
                        mod_id,
                        sub_param,
                        std::slice::from_ref(body),
                        &mut l_env,
                        true,
                        &mut lb,
                        indent + 2,
                    );
                    out.push_str(&cpre);
                    out.push_str(&format!(
                        "{pad}for ({init_s}; {cond_s}; {upd_s}) {{\n{lb}{pad}}}\n"
                    ));
                }
                UiStmt::ForOf {
                    binding,
                    iterable,
                    body,
                    ..
                } => {
                    let mut pre = String::new();
                    let (arr_ts, arr_chain, elem_ty) =
                        self.resolve_list_array_source(mod_id, env, iterable);
                    out.push_str(&pre);
                    let uid = self.fresh_uid();
                    let iv = format!("__sfi_{uid}");
                    let av = format!("__sfa_{uid}");
                    let mut l_env = env.clone();
                    if let UiBindingPattern::Ident(iname, _) = binding {
                        let key_field = infer_default_key_field(self.layout, &elem_ty);
                        let dirty_slot =
                            self.dirty_list_slots.get(&arr_chain).copied().unwrap_or(0);
                        l_env.insert(
                            iname.clone(),
                            ViewBinding::RowSlice {
                                item_ts: format!("{av}[{iv}]"),
                                idx_ts: iv.clone(),
                                arr_chain,
                                ty: elem_ty,
                                key_field,
                                dirty_list_slot: dirty_slot,
                            },
                        );
                    }
                    let mut lb = String::new();
                    self.emit_sub_stmts(
                        mod_id,
                        sub_param,
                        std::slice::from_ref(body),
                        &mut l_env,
                        true,
                        &mut lb,
                        indent + 2,
                    );
                    let _ = &mut pre;
                    out.push_str(&format!(
                        "{pad}{{ const {av} = {arr_ts}; for (let {iv} = 0; {iv} < {av}.length; {iv}++) {{\n{lb}{pad}}} }}\n"
                    ));
                }
                UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
                    let mut pre = String::new();
                    let cs = self.emit_view_expr(mod_id, env, cond, &mut pre, indent);
                    let mut lb = String::new();
                    let mut l_env = env.clone();
                    self.emit_sub_stmts(
                        mod_id,
                        sub_param,
                        std::slice::from_ref(body),
                        &mut l_env,
                        true,
                        &mut lb,
                        indent + 2,
                    );
                    out.push_str(&pre);
                    out.push_str(&format!("{pad}while ({cs}) {{\n{lb}{pad}}}\n"));
                }
                UiStmt::Expr(e, _) => {
                    self.emit_sub_call_expr(mod_id, sub_param, e, env, in_loop, out, indent);
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn emit_sub_call_expr(
        &mut self,
        mod_id: ModuleId,
        sub_param: &str,
        expr: &UiExpr,
        env: &mut BTreeMap<String, ViewBinding>,
        in_loop: bool,
        out: &mut String,
        indent: usize,
    ) {
        let pad = " ".repeat(indent);
        let UiExpr::Call {
            callee, args, span, ..
        } = expr.peel_parens()
        else {
            return;
        };

        // Helper sub-function call `sensorsSubs(m.sensors, sub)`!
        if let Some(ResolvedSymbol::Helper(hid)) = self.prog.resolve_member_symbol(mod_id, callee) {
            let helper = self.prog.helpers[hid].clone();
            if helper.params.len() >= 2
                && let Some(UiCallArg::Expr(slice_arg)) = args.first()
                && let Some(sb) = self.try_resolve_slice_binding(mod_id, env, slice_arg)
            {
                let mut h_env = BTreeMap::new();
                if let Some(p0) = helper.params[0].ident_name() {
                    h_env.insert(p0.to_owned(), sb);
                }
                let h_sub_param = helper.params[1].ident_name().unwrap_or("sub").to_owned();
                self.emit_sub_stmts(
                    helper.module_id,
                    &h_sub_param,
                    &helper.body,
                    &mut h_env,
                    in_loop,
                    out,
                    indent,
                );
                return;
            }
        }

        let UiExpr::Member {
            object,
            prop: method,
            optional: false,
            ..
        } = callee.peel_parens()
        else {
            return;
        };
        if !matches!(object.peel_parens(), UiExpr::Ident(n, _) if n == sub_param) {
            return;
        }

        let opts_idx = if method == "frame" { 1 } else { 2 };
        let opts_expr = args.get(opts_idx).and_then(|a| match a {
            UiCallArg::Expr(e) => Some(e),
            UiCallArg::Spread(_, _) => None,
        });

        // `PUI610`: subscription inside a loop MUST carry `{ key: ... }`!
        let mut key_expr_ts = "\"\"".to_owned();
        let mut restart_on_ts = "\"\"".to_owned();
        let mut button_on_mode = "\"press\"".to_owned();
        let mut has_explicit_key = false;

        if let Some(oe) = opts_expr
            && let UiExpr::Object(oprops, _) = oe.peel_parens()
        {
            for p in oprops {
                if let UiObjProp::KeyVal { key, value, .. } = p {
                    match key.as_str() {
                        "key" => {
                            has_explicit_key = true;
                            let mut pre = String::new();
                            let kv = self.emit_view_expr(mod_id, env, value, &mut pre, indent);
                            out.push_str(&pre);
                            key_expr_ts = format!("(\"\" + ({kv}))");
                        }
                        "restartOn" => {
                            let mut pre = String::new();
                            let rv = self.emit_view_expr(mod_id, env, value, &mut pre, indent);
                            out.push_str(&pre);
                            restart_on_ts = format!("(\"\" + ({rv}))");
                        }
                        "on" => {
                            if let UiExpr::String(s, _) = value.peel_parens() {
                                button_on_mode = quote_js_str(s);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        if in_loop && !has_explicit_key {
            let sp: UiSpan = self.prog.span_of(mod_id, *span);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI610",
                sp,
                format!(
                    "Subscription `sub.{method}(...)` inside a loop requires an explicit `{{ key }}` option to distinguish instances."
                ),
                "Pass `{ key: item.id }` (or `{ key: i }`) as the options argument.".to_owned(),
            ));
            return;
        }

        let site_id = self.next_sub_site_id;
        self.next_sub_site_id += 1;

        // Hoist the subscription callback `(arg) => someTx(slice, ...)`!
        let handler_arg_idx = if method == "frame" { 0 } else { 1 };
        let Some(UiCallArg::Expr(cb_expr)) = args.get(handler_arg_idx) else {
            return;
        };
        let (cb_hid, cb_setup, sub_cinst) =
            self.hoist_sub_callback(mod_id, site_id, cb_expr, env, indent);
        out.push_str(&cb_setup);

        match method.as_str() {
            "every" => {
                if let Some(UiCallArg::Expr(ms_e)) = args.first() {
                    let mut pre = String::new();
                    let ms_ts = self.emit_view_expr(mod_id, env, ms_e, &mut pre, indent);
                    out.push_str(&pre);
                    out.push_str(&format!(
                        "{pad}__pui_subTimer({site_id}, {key_expr_ts}, 1, +({ms_ts}), \"\", {cb_hid}, {sub_cinst});\n"
                    ));
                }
            }
            "after" => {
                if let Some(UiCallArg::Expr(ms_e)) = args.first() {
                    let mut pre = String::new();
                    let ms_ts = self.emit_view_expr(mod_id, env, ms_e, &mut pre, indent);
                    out.push_str(&pre);
                    out.push_str(&format!(
                        "{pad}__pui_subTimer({site_id}, {key_expr_ts}, 0, +({ms_ts}), {restart_on_ts}, {cb_hid}, {sub_cinst});\n"
                    ));
                }
            }
            "frame" => {
                out.push_str(&format!(
                    "{pad}__pui_subFrame({site_id}, {key_expr_ts}, {cb_hid}, {sub_cinst});\n"
                ));
            }
            "button" => {
                if let Some(UiCallArg::Expr(btn_e)) = args.first() {
                    let mut pre = String::new();
                    let btn_ts = self.emit_view_expr(mod_id, env, btn_e, &mut pre, indent);
                    out.push_str(&pre);
                    out.push_str(&format!(
                        "{pad}__pui_subButton({site_id}, {key_expr_ts}, \"\" + ({btn_ts}), {button_on_mode}, {cb_hid}, {sub_cinst});\n"
                    ));
                }
            }
            "listen" => {
                if let Some(UiCallArg::Expr(stream_e)) = args.first()
                    && let UiExpr::Member {
                        object: port_obj,
                        prop: member_name,
                        ..
                    } = stream_e.peel_parens()
                    && let Some(ResolvedSymbol::Port(pid)) =
                        self.prog.resolve_member_symbol(mod_id, port_obj)
                {
                    let port = self.prog.ports[pid].clone();
                    self.check_sub_port_capability(mod_id, *span, &port.capability);
                    if let Some(mem) = port
                        .members
                        .iter()
                        .find(|m| m.name == *member_name && m.kind == PortMemberKind::Stream)
                    {
                        out.push_str(&format!(
                            "{pad}__pui_subStream({site_id}, {key_expr_ts}, {}, {}, {cb_hid}, {sub_cinst});\n",
                            port.port_id, mem.op_index
                        ));
                    }
                }
            }
            "task" => {
                if let Some(UiCallArg::Expr(req_call)) = args.first()
                    && let UiExpr::Call {
                        callee: req_callee,
                        args: req_args,
                        ..
                    } = req_call.peel_parens()
                    && let UiExpr::Member {
                        object: port_obj,
                        prop: member_name,
                        ..
                    } = req_callee.peel_parens()
                    && let Some(ResolvedSymbol::Port(pid)) =
                        self.prog.resolve_member_symbol(mod_id, port_obj)
                {
                    let port = self.prog.ports[pid].clone();
                    self.check_sub_port_capability(mod_id, *span, &port.capability);
                    if let Some(mem) = port
                        .members
                        .iter()
                        .find(|m| m.name == *member_name && m.kind == PortMemberKind::Request)
                    {
                        let mut arg_ts = Vec::new();
                        for ra in req_args {
                            if let UiCallArg::Expr(rae) = ra {
                                let mut pre = String::new();
                                let v = self.emit_view_expr(mod_id, env, rae, &mut pre, indent);
                                out.push_str(&pre);
                                arg_ts.push(v);
                            }
                        }
                        out.push_str(&format!(
                            "{pad}__pui_subTask({site_id}, {key_expr_ts}, {}, {}, [{}], {restart_on_ts}, {cb_hid}, {sub_cinst});\n",
                            port.port_id,
                            mem.op_index,
                            arg_ts.join(", ")
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    fn check_sub_port_capability(&mut self, mod_id: ModuleId, span: Span, cap: &str) {
        self.required_capabilities.insert(cap.to_owned());
        if let Some(allowed) = self.allowed_capabilities
            && !allowed.contains(cap)
        {
            let sp = self.prog.span_of(mod_id, span);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI620",
                sp,
                format!(
                    "Subscription uses port capability `{cap}`, which is not declared by the target host."
                ),
                format!("Add `{cap}` to allowed target capabilities or guard with another build target."),
            ));
        }
    }

    fn hoist_sub_callback(
        &mut self,
        mod_id: ModuleId,
        site_id: u16,
        cb_expr: &UiExpr,
        env: &BTreeMap<String, ViewBinding>,
        indent: usize,
    ) -> (u16, String, String) {
        let pad = " ".repeat(indent);
        let sub_cinst = format!("__sub_cinst_{site_id}");
        let mut slots = SlotCounter::default();
        let mut mount_cap = String::new();
        let mut dummy_patch = String::new();
        let (hid_s, _, _, _) = self.hoist_handler_value(
            mod_id,
            cb_expr,
            env,
            &mut slots,
            &sub_cinst,
            &mut mount_cap,
            &mut dummy_patch,
            indent + 2,
        );
        let hid: u16 = hid_s.parse().unwrap_or(0);
        let setup = format!(
            "{pad}const {sub_cinst} = __pui_allocSubCap({}, {});\n{mount_cap}",
            slots.cap_num_slots, slots.cap_str_slots
        );
        (hid, setup, sub_cinst)
    }
}

// ============================================================================
// Helper Types & Pure Utility Functions
// ============================================================================

#[derive(Clone, Debug)]
enum HandlerBinding {
    EventArg(String),
    StaticLens(u16),
    RowLens {
        lens_id: u16,
        hint_slot: usize,
        rk_num_slot: Option<usize>,
        rk_str_slot: Option<usize>,
        field_caps: BTreeMap<String, (usize, bool)>,
    },
    CapNum(usize),
    CapStr(usize),
    LocalObj(BTreeMap<String, (usize, LocalFieldKind)>),
    CapHandlerProp(usize, usize),
    PropsMap(BTreeMap<String, HandlerBinding>),
}

fn push_flat_scalar_queue_slot(
    vts: &str,
    kind: crate::engine::compiler::ui::model::FlatScalarKind,
    nums: &mut Vec<String>,
    strs: &mut Vec<String>,
) {
    use crate::engine::compiler::ui::model::FlatScalarKind;
    match kind {
        FlatScalarKind::Number | FlatScalarKind::NullableNumber => nums.push(format!("+({vts})")),
        FlatScalarKind::Boolean => nums.push(format!("(({vts}) ? 1 : 0)")),
        FlatScalarKind::String => strs.push(format!("(\"\" + ({vts}))")),
        FlatScalarKind::NullableString => {
            nums.push(format!("(({vts}) === null ? 0 : 1)"));
            strs.push(format!("(({vts}) === null ? \"\" : (\"\" + ({vts})))"));
        }
    }
}

#[must_use]
pub fn is_event_attr_name(name: &str) -> bool {
    name.len() >= 3 && name.starts_with("on") && name.as_bytes()[2].is_ascii_uppercase()
}

pub(crate) fn peel_const_table_expr(expr: &UiExpr) -> &UiExpr {
    let mut cur = expr.peel_parens();
    loop {
        match cur {
            UiExpr::Paren(inner, _)
            | UiExpr::NonNull(inner, _)
            | UiExpr::TypeAs { expr: inner, .. } => {
                cur = inner.peel_parens();
            }
            UiExpr::Call { callee, args, .. } => {
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && let UiExpr::Ident(on, _) = object.peel_parens()
                    && on == "Object"
                    && prop == "freeze"
                    && args.len() == 1
                    && let UiCallArg::Expr(inner) = &args[0]
                {
                    cur = inner.peel_parens();
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    cur
}

fn resolve_static_const_array(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    object: &UiExpr,
    env: &BTreeMap<String, ViewBinding>,
    scalar_ast_by_ts: &BTreeMap<String, UiExpr>,
) -> Option<(
    String,
    Vec<crate::engine::compiler::ui::ast::UiArrayElem>,
)> {
    if let Some(ResolvedSymbol::Const(cid)) = prog.resolve_member_symbol(mod_id, object)
        && let UiExpr::Array(elems, _) = peel_const_table_expr(&prog.consts[cid].init)
    {
        return Some((prog.consts[cid].mangled_name.clone(), elems.clone()));
    }
    let expr_ts = match object.peel_parens() {
        UiExpr::Ident(n, _) => match env.get(n) {
            Some(ViewBinding::ScalarExpr { expr_ts, .. }) => Some(expr_ts.clone()),
            _ => None,
        },
        UiExpr::Member {
            object: obj, prop, ..
        } => {
            if let UiExpr::Ident(pn, _) = obj.peel_parens()
                && let Some(ViewBinding::PropsObject(pmap)) = env.get(pn)
            {
                match pmap.get(prop) {
                    Some(ViewBinding::ScalarExpr { expr_ts, .. }) => Some(expr_ts.clone()),
                    None => return Some(("[]".to_owned(), Vec::new())),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }?;
    let ast = scalar_ast_by_ts.get(&expr_ts)?;
    if let UiExpr::Array(elems, _) = peel_const_table_expr(ast) {
        return Some((expr_ts, elems.clone()));
    }
    if let UiExpr::Ident(cname, _) = peel_const_table_expr(ast) {
        for c in &prog.consts {
            if (c.local_name == *cname || c.mangled_name == *cname)
                && let UiExpr::Array(elems, _) = peel_const_table_expr(&c.init)
            {
                return Some((c.mangled_name.clone(), elems.clone()));
            }
        }
    }
    None
}

fn substitute_local_consts_in_expr(
    expr: &UiExpr,
    local_consts: &BTreeMap<String, UiExpr>,
    depth: usize,
) -> UiExpr {
    if depth > 12 {
        return expr.clone();
    }
    match expr.peel_parens() {
        UiExpr::Ident(name, _) => {
            if let Some(found) = local_consts.get(name) {
                return substitute_local_consts_in_expr(found, local_consts, depth + 1);
            }
            expr.clone()
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            span,
        } => UiExpr::Cond {
            cond: Box::new(substitute_local_consts_in_expr(
                cond,
                local_consts,
                depth + 1,
            )),
            then_expr: Box::new(substitute_local_consts_in_expr(
                then_expr,
                local_consts,
                depth + 1,
            )),
            else_expr: Box::new(substitute_local_consts_in_expr(
                else_expr,
                local_consts,
                depth + 1,
            )),
            span: *span,
        },
        UiExpr::Binary {
            op,
            left,
            right,
            span,
        } => UiExpr::Binary {
            op: *op,
            left: Box::new(substitute_local_consts_in_expr(
                left,
                local_consts,
                depth + 1,
            )),
            right: Box::new(substitute_local_consts_in_expr(
                right,
                local_consts,
                depth + 1,
            )),
            span: *span,
        },
        UiExpr::Call {
            callee,
            type_args,
            args,
            optional,
            span,
        } => UiExpr::Call {
            callee: Box::new((**callee).clone()),
            type_args: type_args.clone(),
            args: args
                .iter()
                .map(|a| match a {
                    UiCallArg::Expr(ae) => UiCallArg::Expr(substitute_local_consts_in_expr(
                        ae,
                        local_consts,
                        depth + 1,
                    )),
                    UiCallArg::Spread(ae, sp) => UiCallArg::Spread(
                        substitute_local_consts_in_expr(ae, local_consts, depth + 1),
                        *sp,
                    ),
                })
                .collect(),
            optional: *optional,
            span: *span,
        },
        _ => expr.clone(),
    }
}

fn expr_references_prop_params(expr: &UiExpr, prop_params: &BTreeSet<String>) -> bool {
    if prop_params.is_empty() {
        return false;
    }
    match expr.peel_parens() {
        UiExpr::Ident(n, _) => prop_params.contains(n),
        UiExpr::Member { object, .. } | UiExpr::Unary { expr: object, .. } => {
            expr_references_prop_params(object, prop_params)
        }
        UiExpr::Binary { left, right, .. } | UiExpr::Index { object: left, index: right, .. } => {
            expr_references_prop_params(left, prop_params)
                || expr_references_prop_params(right, prop_params)
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            expr_references_prop_params(cond, prop_params)
                || expr_references_prop_params(then_expr, prop_params)
                || expr_references_prop_params(else_expr, prop_params)
        }
        UiExpr::Call { callee, args, .. } => {
            expr_references_prop_params(callee, prop_params)
                || args.iter().any(|a| match a {
                    UiCallArg::Expr(ae) | UiCallArg::Spread(ae, _) => {
                        expr_references_prop_params(ae, prop_params)
                    }
                })
        }
        _ => false,
    }
}

fn expr_guaranteed_non_nullish(expr: &UiExpr) -> bool {
    match peel_const_table_expr(expr) {
        UiExpr::String(..)
        | UiExpr::Number(..)
        | UiExpr::Bool(..)
        | UiExpr::Template { .. }
        | UiExpr::Array(..)
        | UiExpr::Object(..) => true,
        UiExpr::NonNull(..) => true,
        UiExpr::Unary { .. } => true,
        UiExpr::Binary { op, left, right, .. } => match op {
            BinaryOp::And | BinaryOp::Or | BinaryOp::Nullish => {
                expr_guaranteed_non_nullish(left) && expr_guaranteed_non_nullish(right)
            }
            _ => true,
        },
        UiExpr::Cond {
            then_expr,
            else_expr,
            ..
        } => expr_guaranteed_non_nullish(then_expr) && expr_guaranteed_non_nullish(else_expr),
        _ => false,
    }
}

fn eval_static_truthiness(expr: &UiExpr) -> Option<bool> {
    match expr.peel_parens() {
        UiExpr::Bool(b, _) => Some(*b),
        UiExpr::Undefined(_) | UiExpr::Null(_) => Some(false),
        UiExpr::String(s, _) => Some(!s.is_empty()),
        UiExpr::Number(n, _, _) => Some(*n != 0.0 && !n.is_nan()),
        _ => None,
    }
}

fn make_prop_ast_child_safe(
    expr: &UiExpr,
    pvar: &str,
    sp: Span,
    guaranteed_non_nullish: bool,
) -> UiExpr {
    let wrap_ident = |id_e: UiExpr| -> UiExpr {
        if guaranteed_non_nullish {
            UiExpr::NonNull(Box::new(id_e), sp)
        } else {
            id_e
        }
    };
    match peel_const_table_expr(expr) {
        s @ (UiExpr::String(..)
        | UiExpr::Number(..)
        | UiExpr::Bool(..)
        | UiExpr::Null(..)
        | UiExpr::Undefined(..)
        | UiExpr::Array(..)) => s.clone(),
        UiExpr::Cond {
            then_expr,
            else_expr,
            span,
            ..
        } => {
            // If `then_expr` and `else_expr` are static string literals (e.g. `variant={cond ? "primary" : "secondary"}`),
            // rewrite `cond` to `pvar === then_str` so `child_env` evaluates `pvar` cleanly without needing `caller_env`!
            if let (UiExpr::String(ts, tsp), UiExpr::String(es, esp)) =
                (then_expr.peel_parens(), else_expr.peel_parens())
            {
                return UiExpr::Cond {
                    cond: Box::new(UiExpr::Binary {
                        op: BinaryOp::StrictEq,
                        left: Box::new(UiExpr::Ident(pvar.to_owned(), *span)),
                        right: Box::new(UiExpr::String(ts.clone(), *tsp)),
                        span: *span,
                    }),
                    then_expr: Box::new(UiExpr::String(ts.clone(), *tsp)),
                    else_expr: Box::new(UiExpr::String(es.clone(), *esp)),
                    span: *span,
                };
            }
            wrap_ident(UiExpr::Ident(pvar.to_owned(), sp))
        }
        _ => wrap_ident(UiExpr::Ident(pvar.to_owned(), sp)),
    }
}

fn eval_literal_eq(left: &UiExpr, right: &UiExpr) -> Option<bool> {
    if (matches!(left, UiExpr::NonNull(..))
        && matches!(right.peel_parens(), UiExpr::Undefined(_) | UiExpr::Null(_)))
        || (matches!(right, UiExpr::NonNull(..))
            && matches!(left.peel_parens(), UiExpr::Undefined(_) | UiExpr::Null(_)))
    {
        return Some(false);
    }
    match (left.peel_parens(), right.peel_parens()) {
        (UiExpr::String(a, _), UiExpr::String(b, _)) => Some(a == b),
        (UiExpr::Number(a, _, _), UiExpr::Number(b, _, _)) => Some(a == b),
        (UiExpr::Bool(a, _), UiExpr::Bool(b, _)) => Some(a == b),
        (UiExpr::Undefined(_), UiExpr::Undefined(_)) | (UiExpr::Null(_), UiExpr::Null(_)) => {
            Some(true)
        }
        (
            UiExpr::Undefined(_) | UiExpr::Null(_),
            UiExpr::String(..) | UiExpr::Number(..) | UiExpr::Bool(..),
        )
        | (
            UiExpr::String(..) | UiExpr::Number(..) | UiExpr::Bool(..),
            UiExpr::Undefined(_) | UiExpr::Null(_),
        ) => Some(false),
        _ => None,
    }
}

fn substitute_view_class_ast(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    expr: &UiExpr,
    env: &BTreeMap<String, ViewBinding>,
    scalar_ast_by_ts: &BTreeMap<String, UiExpr>,
    depth: usize,
) -> UiExpr {
    if depth > 14 {
        return expr.clone();
    }
    if let UiExpr::NonNull(inner, sp) = expr {
        return UiExpr::NonNull(
            Box::new(substitute_view_class_ast(
                prog,
                mod_id,
                inner,
                env,
                scalar_ast_by_ts,
                depth + 1,
            )),
            *sp,
        );
    }
    match expr.peel_parens() {
        UiExpr::Ident(name, _) => {
            if let Some(ViewBinding::ScalarExpr { expr_ts, .. }) = env.get(name)
                && expr_ts != name
                && let Some(ast) = scalar_ast_by_ts.get(expr_ts)
            {
                return substitute_view_class_ast(
                    prog,
                    mod_id,
                    ast,
                    env,
                    scalar_ast_by_ts,
                    depth + 1,
                );
            }
            if let Some(ResolvedSymbol::Const(cid)) = prog.resolve_value(mod_id, name) {
                return peel_const_table_expr(&prog.consts[cid].init).clone();
            }
            expr.clone()
        }
        UiExpr::Member {
            object, prop, span, ..
        } => {
            if let UiExpr::Ident(p, _) = object.peel_parens()
                && let Some(ViewBinding::PropsObject(pmap)) = env.get(p)
            {
                return match pmap.get(prop) {
                    None => UiExpr::Undefined(*span),
                    Some(ViewBinding::ScalarExpr { expr_ts, .. }) => {
                        if expr_ts == "true" {
                            UiExpr::Bool(true, *span)
                        } else if let Some(ast) = scalar_ast_by_ts.get(expr_ts) {
                            substitute_view_class_ast(
                                prog,
                                mod_id,
                                ast,
                                env,
                                scalar_ast_by_ts,
                                depth + 1,
                            )
                        } else {
                            expr.clone()
                        }
                    }
                    Some(
                        ViewBinding::SlotProp(_)
                        | ViewBinding::HandlerProp { .. }
                        | ViewBinding::RootSlice { .. }
                        | ViewBinding::RowSlice { .. },
                    ) => UiExpr::NonNull(Box::new(expr.clone()), *span),
                    Some(_) => expr.clone(),
                };
            }
            expr.clone()
        }
        UiExpr::Unary {
            op: crate::engine::compiler::ui::ast::UnaryOp::Not,
            expr: inner,
            span,
        } => {
            let sub =
                substitute_view_class_ast(prog, mod_id, inner, env, scalar_ast_by_ts, depth + 1);
            match sub.peel_parens() {
                UiExpr::Bool(b, _) => UiExpr::Bool(!*b, *span),
                UiExpr::Undefined(_) | UiExpr::Null(_) => UiExpr::Bool(true, *span),
                UiExpr::String(s, _) => UiExpr::Bool(s.is_empty(), *span),
                _ => UiExpr::Unary {
                    op: crate::engine::compiler::ui::ast::UnaryOp::Not,
                    expr: Box::new(sub),
                    span: *span,
                },
            }
        }
        UiExpr::Binary {
            op,
            left,
            right,
            span,
        } => {
            let l2 =
                substitute_view_class_ast(prog, mod_id, left, env, scalar_ast_by_ts, depth + 1);
            let r2 =
                substitute_view_class_ast(prog, mod_id, right, env, scalar_ast_by_ts, depth + 1);
            match op {
                BinaryOp::Nullish => match l2.peel_parens() {
                    UiExpr::Undefined(_) | UiExpr::Null(_) => return r2,
                    UiExpr::String(..) | UiExpr::Number(..) | UiExpr::Bool(..) => return l2,
                    _ => {
                        if matches!(l2, UiExpr::NonNull(..)) {
                            return l2;
                        }
                    }
                },
                BinaryOp::And => match eval_static_truthiness(&l2) {
                    Some(false) => return l2,
                    Some(true) => return r2,
                    None => {}
                },
                BinaryOp::Or => match eval_static_truthiness(&l2) {
                    Some(true) => return l2,
                    Some(false) => return r2,
                    None => {}
                },
                BinaryOp::StrictEq | BinaryOp::Eq => {
                    if let Some(eq) = eval_literal_eq(&l2, &r2) {
                        return UiExpr::Bool(eq, *span);
                    }
                    // Distribute `(c ? "a" : "b") === "a"` so dynamic variant props fold cleanly!
                    if let UiExpr::Cond {
                        cond,
                        then_expr,
                        else_expr,
                        ..
                    } = l2.peel_parens()
                        && let (Some(teq), Some(eeq)) =
                            (eval_literal_eq(then_expr, &r2), eval_literal_eq(else_expr, &r2))
                    {
                        return match (teq, eeq) {
                            (true, true) => UiExpr::Bool(true, *span),
                            (false, false) => UiExpr::Bool(false, *span),
                            (true, false) => (**cond).clone(),
                            (false, true) => UiExpr::Unary {
                                op: crate::engine::compiler::ui::ast::UnaryOp::Not,
                                expr: cond.clone(),
                                span: *span,
                            },
                        };
                    }
                }
                BinaryOp::StrictNeq | BinaryOp::Neq => {
                    if let Some(eq) = eval_literal_eq(&l2, &r2) {
                        return UiExpr::Bool(!eq, *span);
                    }
                }
                _ => {}
            }
            UiExpr::Binary {
                op: *op,
                left: Box::new(l2),
                right: Box::new(r2),
                span: *span,
            }
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            span,
        } => {
            let c2 =
                substitute_view_class_ast(prog, mod_id, cond, env, scalar_ast_by_ts, depth + 1);
            if let UiExpr::Bool(b, _) = c2.peel_parens() {
                return substitute_view_class_ast(
                    prog,
                    mod_id,
                    if *b { then_expr } else { else_expr },
                    env,
                    scalar_ast_by_ts,
                    depth + 1,
                );
            }
            let t2 = substitute_view_class_ast(
                prog,
                mod_id,
                then_expr,
                env,
                scalar_ast_by_ts,
                depth + 1,
            );
            let e2 = substitute_view_class_ast(
                prog,
                mod_id,
                else_expr,
                env,
                scalar_ast_by_ts,
                depth + 1,
            );
            UiExpr::Cond {
                cond: Box::new(c2),
                then_expr: Box::new(t2),
                else_expr: Box::new(e2),
                span: *span,
            }
        }
        UiExpr::Call {
            callee,
            type_args,
            args,
            optional,
            span,
        } => UiExpr::Call {
            callee: Box::new((**callee).clone()),
            type_args: type_args.clone(),
            args: args
                .iter()
                .map(|a| match a {
                    UiCallArg::Expr(ae) => UiCallArg::Expr(substitute_view_class_ast(
                        prog,
                        mod_id,
                        ae,
                        env,
                        scalar_ast_by_ts,
                        depth + 1,
                    )),
                    UiCallArg::Spread(ae, sp) => UiCallArg::Spread(
                        substitute_view_class_ast(
                            prog,
                            mod_id,
                            ae,
                            env,
                            scalar_ast_by_ts,
                            depth + 1,
                        ),
                        *sp,
                    ),
                })
                .collect(),
            optional: *optional,
            span: *span,
        },
        _ => expr.clone(),
    }
}

#[must_use]
pub fn event_kind_code(name: &str) -> i32 {
    match name {
        "onPress" => 1,
        "onLongPress" => 2,
        "onPanStart" => 3,
        "onPanMove" => 4,
        "onPanEnd" => 5,
        "onSwipe" => 6,
        "onFocus" => 7,
        "onBlur" => 8,
        "onInput" => 9,
        "onSubmit" => 10,
        "onScroll" => 11,
        "onEndReached" => 12,
        _ => 0,
    }
}

fn classify_local_init_kind(expr: &UiExpr) -> LocalFieldKind {
    match expr.peel_parens() {
        UiExpr::String(_, _) | UiExpr::Template { .. } => LocalFieldKind::String,
        UiExpr::Bool(_, _) => LocalFieldKind::Boolean,
        _ => LocalFieldKind::Number,
    }
}

fn text_children_are_flat(children: &[UiJsxChild]) -> bool {
    children.iter().all(|c| match c {
        UiJsxChild::Text(_, _) => true,
        UiJsxChild::Element(_) => false,
        UiJsxChild::Expr { expr, .. } => !expr_contains_jsx(expr),
    })
}

fn expr_contains_jsx(expr: &UiExpr) -> bool {
    match expr.peel_parens() {
        UiExpr::Jsx(_) => true,
        UiExpr::Cond {
            then_expr,
            else_expr,
            ..
        } => expr_contains_jsx(then_expr) || expr_contains_jsx(else_expr),
        UiExpr::Binary { left, right, .. } => expr_contains_jsx(left) || expr_contains_jsx(right),
        _ => false,
    }
}

fn flatten_jsx_children(children: &[UiJsxChild], out: &mut Vec<UiJsxChild>) {
    for c in children {
        if let UiJsxChild::Element(jn) = c
            && jn.tag.is_none()
        {
            flatten_jsx_children(&jn.children, out);
            continue;
        }
        out.push(c.clone());
    }
}

fn try_static_number_or_color(expr: &UiExpr) -> Option<String> {
    match expr.peel_parens() {
        UiExpr::Number(_, raw, _) => Some(raw.clone()),
        UiExpr::String(s, _) if s.starts_with('#') => parse_hex_color(s).map(|v| v.to_string()),
        _ => None,
    }
}

#[must_use]
pub fn parse_hex_color(s: &str) -> Option<u32> {
    let hex = s.strip_prefix('#')?;
    match hex.len() {
        6 => u32::from_str_radix(hex, 16)
            .ok()
            .map(|rgb| 0xFF00_0000 | rgb),
        8 => u32::from_str_radix(hex, 16).ok(),
        _ => None,
    }
}

fn extract_numeric_only_format(
    vc: &ViewCompiler<'_>,
    mod_id: ModuleId,
    env: &BTreeMap<String, ViewBinding>,
    expr: &UiExpr,
) -> Option<(String, Vec<UiExpr>, Vec<String>)> {
    match expr.peel_parens() {
        UiExpr::Template { head, parts, .. } if parts.len() == 1 => {
            let (pe, tail) = &parts[0];
            if matches!(
                vc.infer_view_model_type(mod_id, env, pe),
                Some(ModelType::Number)
            ) {
                return Some((head.clone(), vec![pe.clone()], vec![tail.clone()]));
            }
            None
        }
        other => {
            if matches!(
                vc.infer_view_model_type(mod_id, env, other),
                Some(ModelType::Number)
            ) {
                Some((String::new(), vec![other.clone()], vec![String::new()]))
            } else {
                None
            }
        }
    }
}

fn combine_dirty_gates(gates: &[String]) -> String {
    if gates.is_empty() || gates.iter().any(|g| g == "true") {
        return "true".to_owned();
    }
    let mut uniq = Vec::new();
    for g in gates {
        if g != "false" && !uniq.contains(g) {
            uniq.push(g.clone());
        }
    }
    if uniq.is_empty() {
        "false".to_owned()
    } else if uniq.len() == 1 {
        uniq.into_iter().next().expect("len == 1")
    } else {
        format!("({})", uniq.join(" || "))
    }
}

fn normalize_component_body(stmts: &[UiStmt]) -> NormalizedViewBody {
    let mut prelude = Vec::new();
    let mut idx = 0usize;
    while idx < stmts.len() {
        match &stmts[idx] {
            UiStmt::Empty(_) => idx += 1,
            UiStmt::Block(bs, _) => {
                let inner = normalize_component_body(bs);
                return wrap_prelude(prelude, inner);
            }
            st @ UiStmt::Var { .. } => {
                prelude.push(st.clone());
                idx += 1;
            }
            UiStmt::Return(opt, _) => {
                return wrap_prelude(prelude, NormalizedViewBody::Leaf(opt.clone()));
            }
            UiStmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                let then_norm = normalize_component_body(stmt_slice(then_branch));
                let else_norm = if let Some(el) = else_branch {
                    normalize_component_body(stmt_slice(el))
                } else {
                    normalize_component_body(&stmts[idx + 1..])
                };
                return wrap_prelude(
                    prelude,
                    NormalizedViewBody::BranchIf {
                        cond: cond.clone(),
                        then_body: Box::new(then_norm),
                        else_body: Box::new(else_norm),
                    },
                );
            }
            UiStmt::Switch { disc, cases, .. } => {
                let mut arms = Vec::with_capacity(cases.len());
                for c in cases {
                    arms.push((c.test.clone(), normalize_component_body(&c.stmts)));
                }
                if arms.iter().all(|(t, _)| t.is_some()) {
                    arms.push((None, normalize_component_body(&stmts[idx + 1..])));
                }
                return wrap_prelude(
                    prelude,
                    NormalizedViewBody::BranchSwitch {
                        disc: disc.clone(),
                        arms,
                    },
                );
            }
            _ => idx += 1,
        }
    }
    wrap_prelude(prelude, NormalizedViewBody::Leaf(None))
}

fn wrap_prelude(prelude: Vec<UiStmt>, inner: NormalizedViewBody) -> NormalizedViewBody {
    if prelude.is_empty() {
        inner
    } else {
        NormalizedViewBody::WithPrelude {
            stmts: prelude,
            inner: Box::new(inner),
        }
    }
}

fn stmt_slice(s: &UiStmt) -> &[UiStmt] {
    match s {
        UiStmt::Block(b, _) => b.as_slice(),
        other => std::slice::from_ref(other),
    }
}

fn extract_list_render_child(
    node: &UiJsxNode,
) -> Option<(String, Option<String>, NormalizedViewBody)> {
    for ch in &node.children {
        if let UiJsxChild::Expr { expr, .. } = ch
            && let UiExpr::Arrow { params, body, .. } = expr.peel_parens()
        {
            let p0 = params
                .first()
                .and_then(UiParam::ident_name)
                .unwrap_or("__item")
                .to_owned();
            let p1 = params
                .get(1)
                .and_then(UiParam::ident_name)
                .map(str::to_owned);
            let norm = match body {
                UiArrowBody::Expr(e) => NormalizedViewBody::Leaf(Some((**e).clone())),
                UiArrowBody::Block(bs) => normalize_component_body(bs),
            };
            return Some((p0, p1, norm));
        }
    }
    None
}

fn extract_key_field_from_arrow(
    layout: &ModelLayout,
    elem_ty: &ModelType,
    key_arrow: &Option<UiExpr>,
) -> Option<(String, bool)> {
    let Some(arrow) = key_arrow else {
        return None;
    };
    let UiExpr::Arrow { params, body, .. } = arrow.peel_parens() else {
        return None;
    };
    let p0 = params.first()?.ident_name()?;
    let body_e = match body {
        UiArrowBody::Expr(e) => e.peel_parens(),
        UiArrowBody::Block(bs) => bs.iter().find_map(|s| match s {
            UiStmt::Return(Some(e), _) => Some(e.peel_parens()),
            _ => None,
        })?,
    };
    if let UiExpr::Member {
        object,
        prop,
        optional: false,
        ..
    } = body_e
        && matches!(object.peel_parens(), UiExpr::Ident(n, _) if n == p0)
        && let Some(fty) = layout.resolve_single_field(elem_ty, prop)
    {
        match fty {
            ModelType::Number => return Some((prop.clone(), false)),
            ModelType::String | ModelType::StringEnum(_) => return Some((prop.clone(), true)),
            _ => {}
        }
    }
    None
}

fn is_missing_prop_expr(env: &BTreeMap<String, ViewBinding>, expr: &UiExpr) -> bool {
    if let UiExpr::Member {
        object,
        prop,
        optional: false,
        ..
    } = expr.peel_parens()
        && let UiExpr::Ident(on, _) = object.peel_parens()
        && let Some(ViewBinding::PropsObject(pmap)) = env.get(on)
    {
        return !pmap.contains_key(prop);
    }
    false
}

fn find_root_model_in_binding(vb: &ViewBinding) -> Option<String> {
    match vb {
        ViewBinding::RootSlice { expr_ts, .. }
        | ViewBinding::FoundArrayRow {
            arr_ts: expr_ts, ..
        } => {
            let trimmed = expr_ts.trim_start_matches(['(', ' ']);
            if let Some(rest) = trimmed.strip_prefix("__rm")
                && !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            {
                return Some("__rm".to_owned());
            }
            Some("m".to_owned())
        }
        ViewBinding::RowSlice { item_ts, .. } if !item_ts.starts_with("__item") => {
            let trimmed = item_ts.trim_start_matches(['(', ' ']);
            if let Some(rest) = trimmed.strip_prefix("__rm")
                && !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            {
                return Some("__rm".to_owned());
            }
            Some("m".to_owned())
        }
        ViewBinding::PropsObject(pm) => pm.values().find_map(find_root_model_in_binding),
        ViewBinding::SlotProp(p) => p.caller_env.values().find_map(find_root_model_in_binding),
        _ => None,
    }
}

fn find_root_model_expr(env: &BTreeMap<String, ViewBinding>) -> String {
    if let Some(root) = env.values().find_map(find_root_model_in_binding) {
        return root;
    }
    if env
        .values()
        .any(|vb| matches!(vb, ViewBinding::RowSlice { .. }))
    {
        return "__rm".to_owned();
    }
    "m".to_owned()
}

fn is_hoistable_view_local_ident(ident: &str) -> bool {
    (ident.starts_with("__vl_")
        || ident.starts_with("__fidx_")
        || ident.starts_with("__cp_")
        || ident.starts_with("__hp_")
        || ident.starts_with("__cinst")
        || ident.starts_with("__binst")
        || ident.starts_with("__cpar_")
        || ident.starts_with("__canc_")
        || ident.starts_with("__oanc_")
        || ident.starts_with("__reg_")
        || ident.starts_with("__n_")
        || ident.starts_with("__s_")
        || ident.starts_with("__eb"))
        && !matches!(ident, "__root_inst" | "__rm" | "__nb" | "__qb")
}

fn scan_local_double_underscore_idents(ts: &str, out: &mut BTreeSet<String>) {
    let bytes = ts.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let ident = &ts[start..i];
            if is_hoistable_view_local_ident(ident) {
                out.insert(ident.to_owned());
            }
        } else {
            i += 1;
        }
    }
}

fn collect_env_local_idents(
    env: &BTreeMap<String, ViewBinding>,
    out: &mut BTreeSet<String>,
) -> bool {
    for vb in env.values() {
        match vb {
            ViewBinding::RowSlice {
                item_ts, idx_ts, ..
            } => {
                if item_ts.starts_with("__item") {
                    return false;
                }
                scan_local_double_underscore_idents(item_ts, out);
                scan_local_double_underscore_idents(idx_ts, out);
            }
            ViewBinding::FoundArrayRow {
                arr_ts, idx_var, ..
            } => {
                scan_local_double_underscore_idents(arr_ts, out);
                scan_local_double_underscore_idents(idx_var, out);
            }
            ViewBinding::RootSlice { expr_ts, .. } | ViewBinding::ScalarExpr { expr_ts, .. } => {
                scan_local_double_underscore_idents(expr_ts, out);
            }
            ViewBinding::LocalObj { inst_var, .. } => {
                scan_local_double_underscore_idents(inst_var, out);
            }
            ViewBinding::HandlerProp { hid_ts, cinst_ts } => {
                scan_local_double_underscore_idents(hid_ts, out);
                scan_local_double_underscore_idents(cinst_ts, out);
            }
            ViewBinding::SlotProp(p) => {
                if !collect_env_local_idents(&p.caller_env, out) {
                    return false;
                }
            }
            ViewBinding::PropsObject(pm) => {
                if !collect_env_local_idents(pm, out) {
                    return false;
                }
            }
        }
    }
    true
}

fn code_mentions_ident(code: &str, target: &str) -> bool {
    let bytes = code.as_bytes();
    let tlen = target.len();
    if tlen == 0 || bytes.len() < tlen {
        return false;
    }
    let is_id_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let mut pos = 0;
    while let Some(rel) = code[pos..].find(target) {
        let idx = pos + rel;
        let before_ok = idx == 0 || !is_id_char(bytes[idx - 1]);
        let after_ok = idx + tlen == bytes.len() || !is_id_char(bytes[idx + tlen]);
        if before_ok && after_ok {
            return true;
        }
        pos = idx + tlen;
    }
    false
}

fn code_declares_ident(code: &str, target: &str) -> bool {
    code.contains(&format!("const {target} ="))
        || code.contains(&format!("const {target}:"))
        || code.contains(&format!("let {target} ="))
        || code.contains(&format!("let {target}:"))
}

fn collect_hoisted_extra_locals(
    env: &BTreeMap<String, ViewBinding>,
    code1: &str,
    code2: &str,
) -> Option<Vec<String>> {
    let mut candidates = BTreeSet::new();
    if !collect_env_local_idents(env, &mut candidates) {
        return None;
    }
    Some(
        candidates
            .into_iter()
            .filter(|id| {
                (code_mentions_ident(code1, id) || code_mentions_ident(code2, id))
                    && !code_declares_ident(code1, id)
                    && !code_declares_ident(code2, id)
            })
            .collect(),
    )
}

fn resolve_handler_prop_binding(
    env: &BTreeMap<String, ViewBinding>,
    expr: &UiExpr,
) -> Option<HandlerPropPair> {
    match expr.peel_parens() {
        UiExpr::Ident(n, _) => match env.get(n)? {
            ViewBinding::HandlerProp { hid_ts, cinst_ts } => Some(HandlerPropPair {
                hid_ts: hid_ts.clone(),
                cinst_ts: cinst_ts.clone(),
            }),
            _ => None,
        },
        UiExpr::Member {
            object,
            prop,
            optional: false,
            ..
        } => {
            if let UiExpr::Ident(on, _) = object.peel_parens()
                && let Some(ViewBinding::PropsObject(pmap)) = env.get(on)
                && let Some(ViewBinding::HandlerProp { hid_ts, cinst_ts }) = pmap.get(prop)
            {
                return Some(HandlerPropPair {
                    hid_ts: hid_ts.clone(),
                    cinst_ts: cinst_ts.clone(),
                });
            }
            None
        }
        _ => None,
    }
}

struct HandlerPropPair {
    hid_ts: String,
    cinst_ts: String,
}

fn resolve_cap_handler_prop(
    callee: &UiExpr,
    cap_env: &BTreeMap<String, HandlerBinding>,
) -> Option<(usize, usize)> {
    match callee.peel_parens() {
        UiExpr::Ident(n, _) => match cap_env.get(n)? {
            HandlerBinding::CapHandlerProp(h, c) => Some((*h, *c)),
            _ => None,
        },
        UiExpr::Member {
            object,
            prop,
            optional: false,
            ..
        } => {
            if let UiExpr::Ident(on, _) = object.peel_parens()
                && let Some(HandlerBinding::PropsMap(pm)) = cap_env.get(on)
                && let Some(HandlerBinding::CapHandlerProp(h, c)) = pm.get(prop)
            {
                return Some((*h, *c));
            }
            None
        }
        _ => None,
    }
}

fn collect_idents_in_stmt(stmt: &UiStmt, out: &mut BTreeSet<String>) {
    match stmt {
        UiStmt::Block(bs, _) => {
            for b in bs {
                collect_idents_in_stmt(b, out);
            }
        }
        UiStmt::Var { decls, .. } => {
            for d in decls {
                if let Some(init) = &d.init {
                    collect_idents_in_expr(init, out);
                }
            }
        }
        UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) => collect_idents_in_expr(e, out),
        UiStmt::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            collect_idents_in_expr(cond, out);
            collect_idents_in_stmt(then_branch, out);
            if let Some(el) = else_branch {
                collect_idents_in_stmt(el, out);
            }
        }
        _ => {}
    }
}

fn collect_idents_in_expr(expr: &UiExpr, out: &mut BTreeSet<String>) {
    match expr.peel_parens() {
        UiExpr::Ident(n, _) => {
            out.insert(n.clone());
        }
        UiExpr::Member { object, .. }
        | UiExpr::Unary { expr: object, .. }
        | UiExpr::Update { expr: object, .. } => collect_idents_in_expr(object, out),
        UiExpr::Index { object, index, .. }
        | UiExpr::Binary {
            left: object,
            right: index,
            ..
        }
        | UiExpr::Assign {
            target: object,
            value: index,
            ..
        } => {
            collect_idents_in_expr(object, out);
            collect_idents_in_expr(index, out);
        }
        UiExpr::Cond {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_idents_in_expr(cond, out);
            collect_idents_in_expr(then_expr, out);
            collect_idents_in_expr(else_expr, out);
        }
        UiExpr::Call { callee, args, .. } => {
            collect_idents_in_expr(callee, out);
            for a in args {
                {
                    let (UiCallArg::Expr(ae) | UiCallArg::Spread(ae, _)) = a;
                    collect_idents_in_expr(ae, out);
                }
            }
        }
        UiExpr::Object(props, _) => {
            for p in props {
                if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } = p {
                    collect_idents_in_expr(value, out);
                }
            }
        }
        UiExpr::Template { parts, .. } => {
            for (pe, _) in parts {
                collect_idents_in_expr(pe, out);
            }
        }
        _ => {}
    }
}

fn expr_reads_local_or_derived_scalar(env: &BTreeMap<String, ViewBinding>, expr: &UiExpr) -> bool {
    let mut idents = BTreeSet::new();
    collect_idents_in_expr(expr, &mut idents);
    for id in idents {
        match env.get(&id) {
            Some(
                ViewBinding::LocalObj { .. }
                | ViewBinding::ScalarExpr { .. }
                | ViewBinding::FoundArrayRow { .. },
            ) => return true,
            Some(ViewBinding::RowSlice { item_ts, .. }) if !item_ts.starts_with("__item") => {
                return true;
            }
            Some(ViewBinding::PropsObject(pm)) => {
                if pm
                    .values()
                    .any(|v| matches!(v, ViewBinding::ScalarExpr { .. }))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn extract_row_field_chain(
    env: &BTreeMap<String, ViewBinding>,
    expr: &UiExpr,
) -> Option<Vec<String>> {
    match expr.peel_parens() {
        UiExpr::Ident(n, _) => match env.get(n)? {
            ViewBinding::RowSlice { .. } => Some(Vec::new()),
            _ => None,
        },
        UiExpr::Member {
            object,
            prop,
            optional: false,
            ..
        } => {
            if let UiExpr::Ident(on, _) = object.peel_parens()
                && let Some(ViewBinding::PropsObject(pm)) = env.get(on)
                && matches!(pm.get(prop), Some(ViewBinding::RowSlice { .. }))
            {
                return Some(Vec::new());
            }
            let mut base = extract_row_field_chain(env, object)?;
            base.push(prop.clone());
            Some(base)
        }
        _ => None,
    }
}
