//! Compile-time Tailwind class composition (`tw`, `cn`, `twVariants`) and `#hex` -> ABGR `u32` lowering.

use oxide_core::FxHashMap;

use crate::engine::compiler::lexer::Punctuator;

use super::tokens::{
    UiTokKind, find_matching_delim, is_single_string_literal, match_generic_angle_tokens,
    split_top_level_args, strip_outer_parens, tokenize_ui, unquote_string_literal,
};

/// Upper bound on static branch expansion states in a single `class={tw(...)}` expression
/// to prevent exponential compile-time OOM on deeply branching expressions.
const MAX_TW_BRANCH_STATES: usize = 256;

pub(super) struct StyleTable {
    pub next_id: i32,
    pub entries: Vec<(String, i32)>,
    pub map: FxHashMap<String, i32>,
    pub variants: FxHashMap<String, Vec<String>>,
    pub twv_counter: usize,
}

impl StyleTable {
    pub fn new(style_base: i32) -> Self {
        Self {
            next_id: style_base,
            entries: Vec::new(),
            map: FxHashMap::default(),
            variants: FxHashMap::default(),
            twv_counter: 0,
        }
    }

    pub fn register_normalized(&mut self, cls: &str) -> i32 {
        let norm = normalize_class_string(cls);
        if norm.is_empty() {
            return -1;
        }
        if let Some(&id) = self.map.get(&norm) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.map.insert(norm.clone(), id);
        self.entries.push((norm, id));
        id
    }

    pub fn to_json(&self) -> String {
        if self.entries.is_empty() {
            return "{}\n".to_owned();
        }
        let mut out = String::from("{\n");
        for (idx, (cls, id)) in self.entries.iter().enumerate() {
            out.push_str("  \"");
            for ch in cls.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\x08' => out.push_str("\\b"),
                    '\x0c' => out.push_str("\\f"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        out.push_str(&format!("\\u{:04x}", c as u32));
                    }
                    other => out.push(other),
                }
            }
            out.push_str("\": ");
            out.push_str(&id.to_string());
            if idx + 1 < self.entries.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("}\n");
        out
    }
}

pub(super) fn normalize_class_string(cls: &str) -> String {
    cls.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn join_classes(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (true, false) => normalize_class_string(b),
        (false, true) => normalize_class_string(a),
        (false, false) => normalize_class_string(&format!("{a} {b}")),
    }
}

/// Converts `#RGB`, `#RRGGBB`, or `#RRGGBBAA` to PocketJS ABGR `0xAABBGGRR` `u32` hex literal.
pub(super) fn parse_hex_color_to_abgr(hex_str: &str) -> Option<String> {
    let h = hex_str.strip_prefix('#').unwrap_or(hex_str);
    let (r, g, b, a) = match h.len() {
        3 if h.bytes().all(|c| c.is_ascii_hexdigit()) => {
            let d0 = u8::from_str_radix(&h[0..1], 16).ok()?;
            let d1 = u8::from_str_radix(&h[1..2], 16).ok()?;
            let d2 = u8::from_str_radix(&h[2..3], 16).ok()?;
            (d0 * 17, d1 * 17, d2 * 17, 255u8)
        }
        6 if h.bytes().all(|c| c.is_ascii_hexdigit()) => (
            u8::from_str_radix(&h[0..2], 16).ok()?,
            u8::from_str_radix(&h[2..4], 16).ok()?,
            u8::from_str_radix(&h[4..6], 16).ok()?,
            255u8,
        ),
        8 if h.bytes().all(|c| c.is_ascii_hexdigit()) => (
            u8::from_str_radix(&h[0..2], 16).ok()?,
            u8::from_str_radix(&h[2..4], 16).ok()?,
            u8::from_str_radix(&h[4..6], 16).ok()?,
            u8::from_str_radix(&h[6..8], 16).ok()?,
        ),
        _ => return None,
    };
    let u32_val = (u32::from(a) << 24) | (u32::from(b) << 16) | (u32::from(g) << 8) | u32::from(r);
    Some(format!("0x{u32_val:x}"))
}

/// Replaces standalone quoted `'#RRGGBB'` / `"#RRGGBB"` string literal tokens inside `expr`
/// with `0xAABBGGRR`, never corrupting nested quotes inside larger strings.
pub(super) fn replace_hex_color_literals(expr: &str) -> String {
    let Ok(tokens) = tokenize_ui(expr) else {
        return expr.to_owned();
    };
    let mut out = String::with_capacity(expr.len());
    let mut cursor = 0usize;
    for tok in tokens {
        if tok.kind == UiTokKind::String
            && let Ok(unquoted) = unquote_string_literal(tok.text(expr))
            && unquoted.starts_with('#')
            && let Some(conv) = parse_hex_color_to_abgr(&unquoted)
        {
            if tok.start > cursor {
                out.push_str(&expr[cursor..tok.start]);
            }
            out.push_str(&conv);
            cursor = tok.end;
        }
    }
    if cursor < expr.len() {
        out.push_str(&expr[cursor..]);
    }
    out
}

/// Prescans `const IDENT = twVariants([...])` declarations in `src` using the formal token stream.
pub(super) fn prescan_tw_variants(src: &str, style_table: &mut StyleTable) -> Result<(), String> {
    let tokens = tokenize_ui(src)?;
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].kind == UiTokKind::Ident && tokens[i].text(src) == "twVariants" {
            // Find `IDENT [: Type] = twVariants` immediately preceding this token.
            if i >= 2 && tokens[i - 1].is_punct(Punctuator::Equal) {
                // Walk backwards past optional `: Type` annotation to the binding identifier.
                let mut lhs_idx = i - 2;
                let mut paren_d = 0usize;
                let mut brack_d = 0usize;
                let mut brace_d = 0usize;
                let mut ident_idx = lhs_idx;
                loop {
                    let tk = tokens[lhs_idx].kind;
                    match tk {
                        UiTokKind::Punct(Punctuator::RightParen) => paren_d += 1,
                        UiTokKind::Punct(Punctuator::LeftParen) => {
                            paren_d = paren_d.saturating_sub(1)
                        }
                        UiTokKind::Punct(Punctuator::RightBracket) => brack_d += 1,
                        UiTokKind::Punct(Punctuator::LeftBracket) => {
                            brack_d = brack_d.saturating_sub(1)
                        }
                        UiTokKind::Punct(Punctuator::RightBrace) => brace_d += 1,
                        UiTokKind::Punct(Punctuator::LeftBrace) => {
                            brace_d = brace_d.saturating_sub(1)
                        }
                        UiTokKind::Punct(Punctuator::Colon)
                            if paren_d == 0 && brack_d == 0 && brace_d == 0 && lhs_idx > 0 =>
                        {
                            ident_idx = lhs_idx - 1;
                            break;
                        }
                        UiTokKind::Punct(Punctuator::Semicolon) => break,
                        _ => {}
                    }
                    if lhs_idx == 0 {
                        break;
                    }
                    if paren_d == 0
                        && brack_d == 0
                        && brace_d == 0
                        && tokens[lhs_idx].line_terminator_before
                    {
                        break;
                    }
                    lhs_idx -= 1;
                }
                if tokens[ident_idx].kind == UiTokKind::Ident {
                    let ident = tokens[ident_idx].text(src);
                    let mut q = i + 1;
                    if q < tokens.len()
                        && tokens[q].is_punct(Punctuator::Less)
                        && let Some(cg) = match_generic_angle_tokens(&tokens, q)
                    {
                        q = cg + 1;
                    }
                    if q < tokens.len() && tokens[q].is_punct(Punctuator::LeftParen) {
                        let open_p = tokens[q].start;
                        let close_p = find_matching_delim(src, open_p, b'(', b')')?;
                        let arg = src[open_p + 1..close_p].trim();
                        if arg.starts_with('[') {
                            let close_b = find_matching_delim(arg, 0, b'[', b']')?;
                            let items = split_top_level_args(&arg[1..close_b])?;
                            let mut strs = Vec::with_capacity(items.len());
                            let mut all_lit = true;
                            for item in items {
                                if !is_single_string_literal(&item) {
                                    all_lit = false;
                                    break;
                                }
                                strs.push(unquote_string_literal(&item)?);
                            }
                            if all_lit {
                                style_table.variants.insert(ident.to_owned(), strs);
                            }
                        }
                        while i < tokens.len() && tokens[i].start <= close_p {
                            i += 1;
                        }
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(super) enum ClassTerm {
    Const(String),
    Cond {
        cond_expr: String,
        when_true: Vec<ClassTerm>,
        when_false: Vec<ClassTerm>,
    },
    Variant {
        index_expr: String,
        values: Vec<String>,
    },
}

pub(super) fn find_top_level_ternary(
    expr: &str,
) -> Result<Option<(String, String, String)>, String> {
    let tokens = tokenize_ui(expr)?;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut q_pos: Option<usize> = None;
    let mut q_depth = 0i32;

    for tok in tokens {
        match tok.kind {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => par = (par - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => br = (br - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => bk = (bk - 1).max(0),
            UiTokKind::Punct(Punctuator::Question) if par == 0 && br == 0 && bk == 0 => {
                if q_pos.is_none() {
                    q_pos = Some(tok.start);
                    q_depth = 1;
                } else {
                    q_depth += 1;
                }
            }
            UiTokKind::Punct(Punctuator::Colon)
                if par == 0 && br == 0 && bk == 0 && q_pos.is_some() =>
            {
                q_depth -= 1;
                if q_depth == 0 {
                    let qp = q_pos.unwrap();
                    return Ok(Some((
                        expr[..qp].trim().to_owned(),
                        expr[qp + 1..tok.start].trim().to_owned(),
                        expr[tok.end..].trim().to_owned(),
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Finds the rightmost top-level `&&` only when there is no lower-precedence
/// top-level `||` or `??` (preserving ECMAScript operator precedence).
pub(super) fn find_last_top_level_and(expr: &str) -> Result<Option<(String, String)>, String> {
    let tokens = tokenize_ui(expr)?;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut last_and: Option<(usize, usize)> = None;

    for tok in tokens {
        match tok.kind {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => par = (par - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => br = (br - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => bk = (bk - 1).max(0),
            UiTokKind::Punct(Punctuator::LogicalOr | Punctuator::NullishCoalesce)
                if par == 0 && br == 0 && bk == 0 =>
            {
                // Lower-precedence `||` / `??` at top level means splitting on `&&`
                // would invert precedence (`a || b && c` != `(a || b) && c`).
                return Ok(None);
            }
            UiTokKind::Punct(Punctuator::LogicalAnd) if par == 0 && br == 0 && bk == 0 => {
                last_and = Some((tok.start, tok.end));
            }
            _ => {}
        }
    }
    Ok(last_and.map(|(start, end)| {
        (
            expr[..start].trim().to_owned(),
            expr[end..].trim().to_owned(),
        )
    }))
}

pub(super) fn parse_class_term(
    raw_expr: &str,
    style_table: &StyleTable,
    fn_name: &str,
) -> Result<Vec<ClassTerm>, String> {
    let s = strip_outer_parens(raw_expr);
    if s.is_empty() || matches!(s, "false" | "null" | "undefined" | "0") {
        return Ok(vec![ClassTerm::Const(String::new())]);
    }
    if is_single_string_literal(s) {
        return Ok(vec![ClassTerm::Const(unquote_string_literal(s)?)]);
    }
    if let Some((cond, wt, wf)) = find_top_level_ternary(s)? {
        return Ok(vec![ClassTerm::Cond {
            cond_expr: cond,
            when_true: parse_class_term(&wt, style_table, fn_name)?,
            when_false: parse_class_term(&wf, style_table, fn_name)?,
        }]);
    }
    if let Some((cond, rhs)) = find_last_top_level_and(s)? {
        return Ok(vec![ClassTerm::Cond {
            cond_expr: cond,
            when_true: parse_class_term(&rhs, style_table, fn_name)?,
            when_false: vec![ClassTerm::Const(String::new())],
        }]);
    }
    for prefix in ["tw", "cn"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let trimmed = rest.trim_start();
            if trimmed.starts_with('(')
                && let Ok(close) = find_matching_delim(trimmed, 0, b'(', b')')
                && close == trimmed.len() - 1
            {
                let args = split_top_level_args(&trimmed[1..close])?;
                let mut flat = Vec::new();
                for a in args {
                    flat.extend(parse_class_term(&a, style_table, fn_name)?);
                }
                return Ok(flat);
            }
        }
    }
    // Check `VARIANT[indexExpr]`
    if let Some(open_bk) = s.find('[')
        && s.ends_with(']')
    {
        let ident = s[..open_bk].trim();
        if let Some(vals) = style_table.variants.get(ident)
            && let Ok(close_bk) = find_matching_delim(s, open_bk, b'[', b']')
            && close_bk == s.len() - 1
        {
            return Ok(vec![ClassTerm::Variant {
                index_expr: s[open_bk + 1..close_bk].trim().to_owned(),
                values: vals.clone(),
            }]);
        }
    }

    Err(format!(
        "JSX dynamic class={{{raw_expr}}} in {fn_name} cannot be statically expanded; use tw(\"...\", cond && \"...\", cond ? \"a\" : \"b\", VARIANT[idx]) with twVariants([...])"
    ))
}

#[derive(Clone)]
struct ActiveVariant {
    index_expr: String,
    values: Vec<String>,
}

fn count_cond_leaves(terms: &[ClassTerm]) -> Option<usize> {
    let mut leaves: usize = 1;
    for t in terms {
        if let ClassTerm::Cond {
            when_true,
            when_false,
            ..
        } = t
        {
            let lt = count_cond_leaves(when_true)?;
            let lf = count_cond_leaves(when_false)?;
            let sum = lt.checked_add(lf)?;
            leaves = leaves.checked_mul(sum)?;
            if leaves > MAX_TW_BRANCH_STATES {
                return None;
            }
        }
    }
    Some(leaves)
}

pub(super) fn lower_class_terms_to_style_expr(
    terms: &[ClassTerm],
    style_table: &mut StyleTable,
    extra_decls: &mut Vec<String>,
    fn_name: &str,
) -> Result<(bool, String), String> {
    if count_cond_leaves(terms).is_none() {
        return Err(format!(
            "JSX dynamic class expression in {fn_name} exceeds the static expansion limit of {MAX_TW_BRANCH_STATES} combinations; use twVariants([...]) for multi-state styles"
        ));
    }

    fn eval_seq(
        rest: &[ClassTerm],
        prefix_cls: &str,
        active_variant: Option<ActiveVariant>,
        style_table: &mut StyleTable,
        extra_decls: &mut Vec<String>,
        fn_name: &str,
    ) -> Result<String, String> {
        let Some((head, tail)) = rest.split_first() else {
            let Some(av) = active_variant else {
                return Ok(style_table.register_normalized(prefix_cls).to_string());
            };
            let table_ids: Vec<String> = av
                .values
                .iter()
                .map(|v| {
                    style_table
                        .register_normalized(&join_classes(prefix_cls, v))
                        .to_string()
                })
                .collect();
            let arr_var = format!("__TWV_{fn_name}_{}", style_table.twv_counter);
            style_table.twv_counter += 1;
            extra_decls.push(format!(
                "const {arr_var}: number[] = [{}];",
                table_ids.join(", ")
            ));
            return Ok(format!("{arr_var}[{}]", av.index_expr));
        };

        match head {
            ClassTerm::Const(cls) => {
                if let Some(mut av) = active_variant {
                    for v in &mut av.values {
                        *v = join_classes(v, cls);
                    }
                    eval_seq(
                        tail,
                        prefix_cls,
                        Some(av),
                        style_table,
                        extra_decls,
                        fn_name,
                    )
                } else {
                    let next_prefix = join_classes(prefix_cls, cls);
                    eval_seq(tail, &next_prefix, None, style_table, extra_decls, fn_name)
                }
            }
            ClassTerm::Variant { index_expr, values } => {
                if active_variant.is_some() {
                    return Err(format!(
                        "at most one twVariants[...] lookup per class={{...}} is supported in {fn_name}"
                    ));
                }
                let seeded: Vec<String> =
                    values.iter().map(|v| join_classes(prefix_cls, v)).collect();
                eval_seq(
                    tail,
                    "",
                    Some(ActiveVariant {
                        index_expr: index_expr.clone(),
                        values: seeded,
                    }),
                    style_table,
                    extra_decls,
                    fn_name,
                )
            }
            ClassTerm::Cond {
                cond_expr,
                when_true,
                when_false,
            } => {
                let mut t_seq = when_true.clone();
                t_seq.extend_from_slice(tail);
                let mut f_seq = when_false.clone();
                f_seq.extend_from_slice(tail);
                let t_expr = eval_seq(
                    &t_seq,
                    prefix_cls,
                    active_variant.clone(),
                    style_table,
                    extra_decls,
                    fn_name,
                )?;
                let f_expr = eval_seq(
                    &f_seq,
                    prefix_cls,
                    active_variant,
                    style_table,
                    extra_decls,
                    fn_name,
                )?;
                if t_expr == f_expr {
                    Ok(t_expr)
                } else {
                    Ok(format!("(({cond_expr}) ? {t_expr} : {f_expr})"))
                }
            }
        }
    }

    let is_static = terms.iter().all(|t| matches!(t, ClassTerm::Const(_)));
    let code = eval_seq(terms, "", None, style_table, extra_decls, fn_name)?;
    Ok((is_static, code))
}
