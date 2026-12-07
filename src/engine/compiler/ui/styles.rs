//! Compile-time Tailwind class composition (`tw`, `cn`, `twVariants`) and `#hex` -> ABGR `u32` lowering.

use oxide_core::FxHashMap;

use super::scan::{
    find_matching_delim, is_ident_continue, is_ident_start, is_single_string_literal,
    skip_string_or_comment, split_top_level_args, strip_outer_parens, unquote_string_literal,
};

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
                    '\n' => out.push_str("\\n"),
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

/// Replaces quoted `'#RRGGBB'` / `"#RRGGBB"` color literals inside `expr` with `0xAABBGGRR`.
pub(super) fn replace_hex_color_literals(expr: &str) -> String {
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let q = bytes[i];
        if (q == b'\'' || q == b'"') && i + 4 < bytes.len() && bytes[i + 1] == b'#' {
            let mut end = i + 2;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            let hex_len = end - (i + 2);
            if end < bytes.len()
                && bytes[end] == q
                && (hex_len == 3 || hex_len == 6 || hex_len == 8)
                && let Some(conv) = parse_hex_color_to_abgr(&expr[i + 1..end])
            {
                out.push_str(&conv);
                i = end + 1;
                continue;
            }
        }
        let ch = expr[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Prescans `const IDENT = twVariants([...])` declarations in `src`.
pub(super) fn prescan_tw_variants(src: &str, style_table: &mut StyleTable) -> Result<(), String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut p = 0usize;
    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        if src[p..].starts_with("twVariants") {
            let prev = if p > 0 { bytes[p - 1] } else { 0 };
            let after_idx = p + "twVariants".len();
            let after_ch = bytes.get(after_idx).copied().unwrap_or(0);
            if !is_ident_continue(prev) && !is_ident_continue(after_ch) {
                // Look backwards for `const IDENT =`
                let prefix = src[..p].trim_end();
                if let Some(before_eq) = prefix.strip_suffix('=') {
                    let lhs = before_eq
                        .rsplit(['\n', ';', '{', '}'])
                        .next()
                        .unwrap_or(before_eq)
                        .trim_end();
                    // Strip optional `: Type` annotation
                    let ident_part = lhs.split(':').next().unwrap_or(lhs).trim_end();
                    let ib = ident_part.as_bytes();
                    let mut start_id = ib.len();
                    while start_id > 0 && is_ident_continue(ib[start_id - 1]) {
                        start_id -= 1;
                    }
                    let ident = &ident_part[start_id..];
                    if !ident.is_empty() && is_ident_start(ident.as_bytes()[0]) {
                        let mut q = after_idx;
                        while q < len && bytes[q].is_ascii_whitespace() {
                            q += 1;
                        }
                        if q < len && bytes[q] == b'<' {
                            q = find_matching_delim(src, q, b'<', b'>')? + 1;
                            while q < len && bytes[q].is_ascii_whitespace() {
                                q += 1;
                            }
                        }
                        if q < len && bytes[q] == b'(' {
                            let close_p = find_matching_delim(src, q, b'(', b')')?;
                            let arg = src[q + 1..close_p].trim();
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
                            p = close_p + 1;
                            continue;
                        }
                    }
                }
            }
        }
        p += 1;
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
    let bytes = expr.as_bytes();
    let mut p = 0usize;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut q_pos: Option<usize> = None;
    let mut q_depth = 0i32;

    while p < bytes.len() {
        let next = skip_string_or_comment(expr, p)?;
        if next != p {
            p = next;
            continue;
        }
        let ch = bytes[p];
        match ch {
            b'(' => par += 1,
            b')' => par = (par - 1).max(0),
            b'{' => br += 1,
            b'}' => br = (br - 1).max(0),
            b'[' => bk += 1,
            b']' => bk = (bk - 1).max(0),
            b'?' if par == 0 && br == 0 && bk == 0 => {
                let next_ch = bytes.get(p + 1).copied().unwrap_or(0);
                if next_ch != b'.' && next_ch != b'?' {
                    if q_pos.is_none() {
                        q_pos = Some(p);
                        q_depth = 1;
                    } else {
                        q_depth += 1;
                    }
                } else if next_ch == b'?' {
                    p += 2;
                    continue;
                }
            }
            b':' if par == 0 && br == 0 && bk == 0 && q_pos.is_some() => {
                q_depth -= 1;
                if q_depth == 0 {
                    let qp = q_pos.unwrap();
                    return Ok(Some((
                        expr[..qp].trim().to_owned(),
                        expr[qp + 1..p].trim().to_owned(),
                        expr[p + 1..].trim().to_owned(),
                    )));
                }
            }
            _ => {}
        }
        p += 1;
    }
    Ok(None)
}

pub(super) fn find_last_top_level_and(expr: &str) -> Result<Option<(String, String)>, String> {
    let bytes = expr.as_bytes();
    let mut p = 0usize;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut last_and: Option<usize> = None;

    while p < bytes.len() {
        let next = skip_string_or_comment(expr, p)?;
        if next != p {
            p = next;
            continue;
        }
        let ch = bytes[p];
        match ch {
            b'(' => par += 1,
            b')' => par = (par - 1).max(0),
            b'{' => br += 1,
            b'}' => br = (br - 1).max(0),
            b'[' => bk += 1,
            b']' => bk = (bk - 1).max(0),
            b'&' if par == 0 && br == 0 && bk == 0 && bytes.get(p + 1) == Some(&b'&') => {
                last_and = Some(p);
                p += 2;
                continue;
            }
            _ => {}
        }
        p += 1;
    }
    Ok(last_and.map(|pos| {
        (
            expr[..pos].trim().to_owned(),
            expr[pos + 2..].trim().to_owned(),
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

pub(super) fn lower_class_terms_to_style_expr(
    terms: &[ClassTerm],
    style_table: &mut StyleTable,
    extra_decls: &mut Vec<String>,
    fn_name: &str,
) -> Result<(bool, String), String> {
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
