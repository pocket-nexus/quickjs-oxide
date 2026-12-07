//! Lexical and structural scanners for TypeScript and TSX source text.

use oxide_core::{FxHashMap, FxHashSet};

#[inline]
pub(super) fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
pub(super) fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Advances past a string literal (`'...'`, `"..."`, `` `...${...}...` ``) or
/// comment (`//...`, `/*...*/`) starting at byte offset `pos`. Returns `pos`
/// unchanged when `src[pos..]` does not start a string or comment.
pub(super) fn skip_string_or_comment(src: &str, mut pos: usize) -> Result<usize, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if pos >= len {
        return Ok(pos);
    }
    let ch = bytes[pos];
    if ch == b'"' || ch == b'\'' {
        let quote = ch;
        pos += 1;
        while pos < len && bytes[pos] != quote {
            if bytes[pos] == b'\\' {
                pos += 1;
            }
            pos += 1;
        }
        return if pos < len {
            Ok(pos + 1)
        } else {
            Err(format!("unterminated string literal at byte {pos}"))
        };
    }
    if ch == b'`' {
        pos += 1;
        while pos < len && bytes[pos] != b'`' {
            if bytes[pos] == b'\\' {
                pos = (pos + 2).min(len);
                continue;
            }
            if bytes[pos] == b'$' && pos + 1 < len && bytes[pos + 1] == b'{' {
                let close = find_matching_delim(src, pos + 1, b'{', b'}')?;
                pos = close + 1;
                continue;
            }
            pos += 1;
        }
        return if pos < len {
            Ok(pos + 1)
        } else {
            Err(format!("unterminated template literal at byte {pos}"))
        };
    }
    if ch == b'/' && pos + 1 < len && bytes[pos + 1] == b'/' {
        pos += 2;
        while pos < len && bytes[pos] != b'\n' {
            pos += 1;
        }
        return Ok(pos);
    }
    if ch == b'/' && pos + 1 < len && bytes[pos + 1] == b'*' {
        pos += 2;
        while pos + 1 < len && !(bytes[pos] == b'*' && bytes[pos + 1] == b'/') {
            pos += 1;
        }
        return if pos + 1 < len {
            Ok(pos + 2)
        } else {
            Err(format!("unterminated block comment at byte {pos}"))
        };
    }
    Ok(pos)
}

/// Finds the matching closing delimiter (`close_ch`) for `open_ch` at `open_pos`.
pub(super) fn find_matching_delim(
    src: &str,
    open_pos: usize,
    open_ch: u8,
    close_ch: u8,
) -> Result<usize, String> {
    let bytes = src.as_bytes();
    if open_pos >= bytes.len() || bytes[open_pos] != open_ch {
        return Err(format!(
            "expected '{}' at byte {open_pos}",
            char::from(open_ch)
        ));
    }
    let mut depth: usize = 1;
    let mut p = open_pos + 1;
    while p < bytes.len() && depth > 0 {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        let b = bytes[p];
        if b == open_ch {
            depth += 1;
        } else if b == close_ch {
            depth -= 1;
            if depth == 0 {
                return Ok(p);
            }
        }
        p += 1;
    }
    Err(format!(
        "unclosed '{}' starting at byte {open_pos}",
        char::from(open_ch)
    ))
}

pub(super) fn strip_outer_parens(mut s: &str) -> &str {
    s = s.trim();
    while s.len() >= 2 && s.as_bytes()[0] == b'(' && s.as_bytes()[s.len() - 1] == b')' {
        if let Ok(close) = find_matching_delim(s, 0, b'(', b')')
            && close == s.len() - 1
        {
            s = s[1..s.len() - 1].trim();
            continue;
        }
        break;
    }
    s
}

/// Splits a comma-separated list at depth 0 (ignoring commas inside `()`, `{}`, `[]`, and TS `<...>`).
pub(super) fn split_top_level_args(src: &str) -> Result<Vec<String>, String> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut p = 0usize;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut ang = 0i32;

    while p < bytes.len() {
        let next = skip_string_or_comment(src, p)?;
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
            b'<' => {
                // Treat `<` after an identifier or `:` as generic angle bracket
                let prev_non_ws = src[..p].trim_end().as_bytes().last().copied().unwrap_or(0);
                if is_ident_continue(prev_non_ws) || prev_non_ws == b':' {
                    ang += 1;
                }
            }
            b'>' => {
                let prev = if p > 0 { bytes[p - 1] } else { 0 };
                if prev != b'=' && ang > 0 {
                    ang -= 1;
                }
            }
            b',' if par == 0 && br == 0 && bk == 0 && ang == 0 => {
                let seg = src[start..p].trim();
                if !seg.is_empty() {
                    out.push(seg.to_owned());
                }
                start = p + 1;
            }
            _ => {}
        }
        p += 1;
    }
    let tail = src[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_owned());
    }
    Ok(out)
}

pub(super) fn is_single_string_literal(expr: &str) -> bool {
    let bytes = expr.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let q = bytes[0];
    if q != b'"' && q != b'\'' {
        return false;
    }
    let mut i = 1usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == q {
            return false;
        }
        i += 1;
    }
    bytes[bytes.len() - 1] == q
}

pub(super) fn unquote_string_literal(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return Err(format!("invalid string literal: {raw}"));
    }
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('\'') => out.push('\''),
                Some('"') => out.push('"'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub(super) struct ParamSpec {
    pub raw: String,
    pub name: String,
    pub type_ann: Option<String>,
    pub default_expr: Option<String>,
    pub is_destructured: bool,
    pub bound_names: Vec<String>,
}

pub(super) fn parse_param_spec_list(params_str: &str) -> Result<Vec<ParamSpec>, String> {
    let parts = split_top_level_args(params_str)?;
    let mut specs = Vec::with_capacity(parts.len());
    for part in parts {
        let bytes = part.as_bytes();
        let mut p = 0usize;
        let mut par = 0i32;
        let mut br = 0i32;
        let mut bk = 0i32;
        let mut ang = 0i32;
        let mut colon_pos: Option<usize> = None;
        let mut eq_pos: Option<usize> = None;

        while p < bytes.len() {
            let next = skip_string_or_comment(&part, p)?;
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
                b'<' if colon_pos.is_some() => ang += 1,
                b'>' if colon_pos.is_some() && p > 0 && bytes[p - 1] != b'=' => {
                    ang = (ang - 1).max(0);
                }
                b':' if par == 0
                    && br == 0
                    && bk == 0
                    && ang == 0
                    && colon_pos.is_none()
                    && eq_pos.is_none() =>
                {
                    colon_pos = Some(p);
                }
                b'=' if par == 0 && br == 0 && bk == 0 && ang == 0 && eq_pos.is_none() => {
                    if p + 1 < bytes.len() && bytes[p + 1] == b'>' {
                        p += 2;
                        continue;
                    }
                    eq_pos = Some(p);
                    break;
                }
                _ => {}
            }
            p += 1;
        }

        let lhs_end = colon_pos.or(eq_pos).unwrap_or(part.len());
        let mut lhs = part[..lhs_end].trim();
        if let Some(stripped) = lhs.strip_suffix('?') {
            lhs = stripped.trim();
        }
        let type_ann = colon_pos.map(|cp| {
            let end = eq_pos.unwrap_or(part.len());
            part[cp + 1..end].trim().to_owned()
        });
        let default_expr = eq_pos.map(|ep| part[ep + 1..].trim().to_owned());

        if lhs.starts_with('{') {
            let bound_names = extract_destructured_bindings(lhs);
            specs.push(ParamSpec {
                raw: part,
                name: "__destructured".to_owned(),
                type_ann,
                default_expr,
                is_destructured: true,
                bound_names,
            });
        } else {
            let clean_name = lhs.strip_prefix("...").unwrap_or(lhs).trim().to_owned();
            let bound = if !clean_name.is_empty() && is_valid_ident(&clean_name) {
                vec![clean_name.clone()]
            } else {
                Vec::new()
            };
            specs.push(ParamSpec {
                raw: part,
                name: clean_name,
                type_ann,
                default_expr,
                is_destructured: false,
                bound_names: bound,
            });
        }
    }
    Ok(specs)
}

fn extract_destructured_bindings(lhs: &str) -> Vec<String> {
    let inner = lhs
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(lhs);
    let Ok(parts) = split_top_level_args(inner) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for item in parts {
        let before_eq = item.split('=').next().unwrap_or(&item).trim();
        let target = if let Some((_k, alias)) = before_eq.split_once(':') {
            alias.trim()
        } else {
            before_eq.strip_prefix("...").unwrap_or(before_eq).trim()
        };
        if is_valid_ident(target) {
            names.push(target.to_owned());
        }
    }
    names
}

pub(super) fn is_valid_ident(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && is_ident_start(b[0]) && b[1..].iter().all(|&c| is_ident_continue(c))
}

#[derive(Clone, Debug)]
pub(super) struct TopLevelFn {
    pub fn_start: usize,
    pub fn_name: String,
    pub params_str: String,
    pub return_type: Option<String>,
    pub body_open: usize,
    pub body_close: usize,
}

pub(super) fn scan_top_level_functions(src: &str) -> Result<Vec<TopLevelFn>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut results = Vec::new();
    let mut p = 0usize;
    let mut brace_depth = 0usize;

    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        let ch = bytes[p];
        if ch == b'{' {
            brace_depth += 1;
            p += 1;
            continue;
        }
        if ch == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            p += 1;
            continue;
        }
        if brace_depth == 0 {
            let prev = if p > 0 { bytes[p - 1] } else { b'\n' };
            if !is_ident_continue(prev)
                && let Some((fn_name, open_paren)) = match_function_header_at(src, p)?
            {
                let close_paren = find_matching_delim(src, open_paren, b'(', b')')?;
                let params_str = src[open_paren + 1..close_paren].to_owned();
                let mut q = close_paren + 1;
                let mut par = 0i32;
                let mut ang = 0i32;
                let mut found_body: Option<usize> = None;
                while q < len {
                    let nq = skip_string_or_comment(src, q)?;
                    if nq != q {
                        q = nq;
                        continue;
                    }
                    let cq = bytes[q];
                    if cq == b'(' {
                        par += 1;
                    } else if cq == b')' {
                        par = (par - 1).max(0);
                    } else if cq == b'<' {
                        ang += 1;
                    } else if cq == b'>' && (q == 0 || bytes[q - 1] != b'=') {
                        ang = (ang - 1).max(0);
                    } else if cq == b';' && par == 0 && ang == 0 {
                        break;
                    } else if cq == b'{' && par == 0 && ang == 0 {
                        found_body = Some(q);
                        break;
                    }
                    q += 1;
                }
                if let Some(body_open) = found_body {
                    let body_close = find_matching_delim(src, body_open, b'{', b'}')?;
                    let ret_raw = src[close_paren + 1..body_open].trim();
                    let return_type = ret_raw
                        .strip_prefix(':')
                        .map(|r| r.trim().to_owned())
                        .filter(|r| !r.is_empty());
                    results.push(TopLevelFn {
                        fn_start: p,
                        fn_name,
                        params_str,
                        return_type,
                        body_open,
                        body_close,
                    });
                    p = body_close + 1;
                    continue;
                }
            }
        }
        p += 1;
    }
    Ok(results)
}

fn match_function_header_at(src: &str, start: usize) -> Result<Option<(String, usize)>, String> {
    let rest = &src[start..];
    let after_export = if let Some(r) = rest.strip_prefix("export") {
        if r.as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_whitespace())
        {
            return Ok(None);
        }
        r.trim_start()
    } else {
        rest
    };
    let Some(after_fn) = after_export.strip_prefix("function") else {
        return Ok(None);
    };
    if after_fn
        .as_bytes()
        .first()
        .is_none_or(|b| !b.is_ascii_whitespace())
    {
        return Ok(None);
    }
    let trimmed = after_fn.trim_start();
    let nb = trimmed.as_bytes();
    if nb.is_empty() || !is_ident_start(nb[0]) {
        return Ok(None);
    }
    let mut end = 1usize;
    while end < nb.len() && is_ident_continue(nb[end]) {
        end += 1;
    }
    let fn_name = trimmed[..end].to_owned();
    let mut offset = src.len() - trimmed.len() + end;
    let bytes = src.as_bytes();
    while offset < bytes.len() && bytes[offset].is_ascii_whitespace() {
        offset += 1;
    }
    if offset < bytes.len() && bytes[offset] == b'<' {
        let close_gen = find_matching_delim(src, offset, b'<', b'>')?;
        offset = close_gen + 1;
        while offset < bytes.len() && bytes[offset].is_ascii_whitespace() {
            offset += 1;
        }
    }
    if offset < bytes.len() && bytes[offset] == b'(' {
        Ok(Some((fn_name, offset)))
    } else {
        Ok(None)
    }
}

/// Scans `interface Name { field: Type; ... }` declarations in `src`.
pub(super) fn scan_interfaces(
    src: &str,
    out: &mut FxHashMap<String, Vec<(String, String)>>,
) -> Result<(), String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut p = 0usize;
    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        let prev = if p > 0 { bytes[p - 1] } else { b'\n' };
        if !is_ident_continue(prev) && src[p..].starts_with("interface") {
            let after = &src[p + "interface".len()..];
            if after
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_whitespace())
            {
                let t = after.trim_start();
                let tb = t.as_bytes();
                if !tb.is_empty() && is_ident_start(tb[0]) {
                    let mut n_end = 1usize;
                    while n_end < tb.len() && is_ident_continue(tb[n_end]) {
                        n_end += 1;
                    }
                    let iface_name = t[..n_end].to_owned();
                    let mut q = src.len() - t.len() + n_end;
                    while q < len && bytes[q] != b'{' && bytes[q] != b';' {
                        let nq = skip_string_or_comment(src, q)?;
                        if nq != q {
                            q = nq;
                        } else {
                            q += 1;
                        }
                    }
                    if q < len && bytes[q] == b'{' {
                        let close = find_matching_delim(src, q, b'{', b'}')?;
                        let body = &src[q + 1..close];
                        let fields = parse_interface_fields(body);
                        out.insert(iface_name, fields);
                        p = close + 1;
                        continue;
                    }
                }
            }
        }
        p += 1;
    }
    Ok(())
}

fn parse_interface_fields(body: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    for raw_line in body.split([';', '\n']) {
        let mut line = raw_line.trim();
        if let Some(idx) = line.find("//") {
            line = line[..idx].trim();
        }
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("readonly")
            && rest
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_whitespace())
        {
            line = rest.trim_start();
        }
        if let Some((k, ty)) = line.split_once(':') {
            let fname = k.trim().trim_end_matches('?').trim();
            let ftype = ty.trim().trim_end_matches(',').trim();
            if is_valid_ident(fname) && !ftype.is_empty() {
                fields.push((fname.to_owned(), ftype.to_owned()));
            }
        }
    }
    fields
}

/// Checks whether `expr` references any identifier in `candidates` (ignoring `.prop` and `{ prop: ... }` keys).
pub(super) fn expr_references_any(expr: &str, candidates: &[String]) -> bool {
    if candidates.is_empty() {
        return false;
    }
    let set: FxHashSet<&str> = candidates.iter().map(String::as_str).collect();
    !collect_referenced_from_set(expr, &set).is_empty()
}

/// Returns the ordered list of identifiers from `candidates` referenced as value bindings in `expr`.
pub(super) fn collect_referenced_candidates(expr: &str, candidates: &[String]) -> Vec<String> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let set: FxHashSet<&str> = candidates.iter().map(String::as_str).collect();
    collect_referenced_from_set(expr, &set)
}

fn collect_referenced_from_set(expr: &str, set: &FxHashSet<&str>) -> Vec<String> {
    let bytes = expr.as_bytes();
    let len = bytes.len();
    let mut found = Vec::new();
    let mut seen = FxHashSet::default();
    let mut p = 0usize;

    while p < len {
        // Inside template literals we MUST scan `${...}` expressions too!
        if bytes[p] == b'`' {
            p += 1;
            while p < len && bytes[p] != b'`' {
                if bytes[p] == b'\\' {
                    p = (p + 2).min(len);
                    continue;
                }
                if bytes[p] == b'$'
                    && p + 1 < len
                    && bytes[p + 1] == b'{'
                    && let Ok(close) = find_matching_delim(expr, p + 1, b'{', b'}')
                {
                    let inner = &expr[p + 2..close];
                    for sub_id in collect_referenced_from_set(inner, set) {
                        if seen.insert(sub_id.clone()) {
                            found.push(sub_id);
                        }
                    }
                    p = close + 1;
                    continue;
                }
                p += 1;
            }
            p = (p + 1).min(len);
            continue;
        }
        if let Ok(next) = skip_string_or_comment(expr, p)
            && next != p
        {
            p = next;
            continue;
        }
        if is_ident_start(bytes[p]) {
            let prev_non_ws = expr[..p].trim_end().as_bytes().last().copied().unwrap_or(0);
            let mut end = p + 1;
            while end < len && is_ident_continue(bytes[end]) {
                end += 1;
            }
            let word = &expr[p..end];
            let after_trimmed = expr[end..].trim_start();
            let is_member_prop = prev_non_ws == b'.';
            // Object literal key `{ foo: bar }` when preceded by `{` or `,` and followed by `:` (not ternary `? a : b`)
            let is_obj_key = (prev_non_ws == b'{' || prev_non_ws == b',')
                && after_trimmed.starts_with(':')
                && !after_trimmed.starts_with("::");
            if !is_member_prop && !is_obj_key && set.contains(word) && seen.insert(word.to_owned())
            {
                found.push(word.to_owned());
            }
            p = end;
            continue;
        }
        p += 1;
    }
    found
}

/// Extracts local `const` / `let` variable names declared inside `body_prefix`.
pub(super) fn extract_local_names(body_prefix: &str) -> Vec<String> {
    let bytes = body_prefix.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < len {
        if let Ok(next) = skip_string_or_comment(body_prefix, p)
            && next != p
        {
            p = next;
            continue;
        }
        if is_ident_start(bytes[p]) {
            let prev = if p > 0 { bytes[p - 1] } else { 0 };
            let mut end = p + 1;
            while end < len && is_ident_continue(bytes[end]) {
                end += 1;
            }
            let kw = &body_prefix[p..end];
            if prev != b'.' && (kw == "const" || kw == "let") {
                let rest = body_prefix[end..].trim_start();
                if rest.starts_with('[') {
                    if let Ok(close) = find_matching_delim(rest, 0, b'[', b']')
                        && let Ok(items) = split_top_level_args(&rest[1..close])
                    {
                        for it in items {
                            let id = it.split('=').next().unwrap_or(&it).trim();
                            if is_valid_ident(id) {
                                out.push(id.to_owned());
                            }
                        }
                    }
                } else if rest.starts_with('{') {
                    out.extend(extract_destructured_bindings(
                        &rest[..find_matching_delim(rest, 0, b'{', b'}')
                            .map(|c| c + 1)
                            .unwrap_or(0)],
                    ));
                } else {
                    let rb = rest.as_bytes();
                    if !rb.is_empty() && is_ident_start(rb[0]) {
                        let mut ie = 1usize;
                        while ie < rb.len() && is_ident_continue(rb[ie]) {
                            ie += 1;
                        }
                        out.push(rest[..ie].to_owned());
                    }
                }
            }
            p = end;
            continue;
        }
        p += 1;
    }
    out
}

/// Pre-normalizes raw JSX character data (`<Text>make sure it's at http://...</Text>`)
/// into JSX string expressions (`<Text>{"make sure it's at http://..."}</Text>`) before
/// any TypeScript lexical scanner (`skip_string_or_comment`, `find_matching_delim`, etc.)
/// runs on the module source.
pub(super) fn normalize_raw_jsx_text(src: &str) -> Result<String, String> {
    if !src.contains('<') {
        return Ok(src.to_owned());
    }
    let (out, _) = normalize_ts_segment(src, 0, None)?;
    Ok(out)
}

fn normalize_ts_segment(
    src: &str,
    start: usize,
    stop_brace: Option<u8>,
) -> Result<(String, usize), String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len.saturating_sub(start));
    let mut p = start;
    let mut brace_depth = 0usize;
    let mut can_start_jsx = true;
    let mut prev_was_dot = false;

    while p < len {
        let b = bytes[p];
        if b.is_ascii_whitespace() {
            out.push(char::from(b));
            p += 1;
            continue;
        }
        if b == b'`' {
            out.push('`');
            p += 1;
            while p < len && bytes[p] != b'`' {
                if bytes[p] == b'\\' {
                    let ch1 = src[p..].chars().next().unwrap();
                    out.push(ch1);
                    p += ch1.len_utf8();
                    if p < len {
                        let ch2 = src[p..].chars().next().unwrap();
                        out.push(ch2);
                        p += ch2.len_utf8();
                    }
                    continue;
                }
                if bytes[p] == b'$' && p + 1 < len && bytes[p + 1] == b'{' {
                    out.push_str("${");
                    let (inner, close_br) = normalize_ts_segment(src, p + 2, Some(b'}'))?;
                    out.push_str(&inner);
                    out.push('}');
                    p = close_br + 1;
                    continue;
                }
                let ch = src[p..].chars().next().unwrap();
                out.push(ch);
                p += ch.len_utf8();
            }
            if p >= len {
                return Err(format!("unterminated template literal at byte {start}"));
            }
            out.push('`');
            p += 1;
            can_start_jsx = false;
            prev_was_dot = false;
            continue;
        }
        if b == b'"'
            || b == b'\''
            || (b == b'/' && p + 1 < len && matches!(bytes[p + 1], b'/' | b'*'))
        {
            let next = skip_string_or_comment(src, p)?;
            out.push_str(&src[p..next]);
            if b == b'"' || b == b'\'' {
                can_start_jsx = false;
                prev_was_dot = false;
            }
            p = next;
            continue;
        }

        if is_ident_start(b) {
            let mut end = p + 1;
            while end < len && is_ident_continue(bytes[end]) {
                end += 1;
            }
            let word = &src[p..end];
            out.push_str(word);
            can_start_jsx = !prev_was_dot
                && matches!(
                    word,
                    "return"
                        | "else"
                        | "case"
                        | "throw"
                        | "yield"
                        | "await"
                        | "typeof"
                        | "void"
                        | "delete"
                        | "in"
                        | "instanceof"
                        | "of"
                );
            prev_was_dot = false;
            p = end;
            continue;
        }

        if b.is_ascii_digit() {
            let mut end = p + 1;
            while end < len
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'.')
            {
                end += 1;
            }
            out.push_str(&src[p..end]);
            can_start_jsx = false;
            prev_was_dot = false;
            p = end;
            continue;
        }

        if b == b'=' && p + 1 < len && bytes[p + 1] == b'>' {
            out.push_str("=>");
            p += 2;
            can_start_jsx = true;
            prev_was_dot = false;
            continue;
        }

        if b == b'<'
            && can_start_jsx
            && let Some((jsx_norm, next_pos)) = try_normalize_jsx_element(src, p)?
        {
            out.push_str(&jsx_norm);
            p = next_pos;
            can_start_jsx = false;
            prev_was_dot = false;
            continue;
        }

        if stop_brace == Some(b'}') {
            if b == b'{' {
                brace_depth += 1;
                out.push('{');
                p += 1;
                can_start_jsx = true;
                prev_was_dot = false;
                continue;
            }
            if b == b'}' {
                if brace_depth == 0 {
                    return Ok((out, p));
                }
                brace_depth -= 1;
                out.push('}');
                p += 1;
                can_start_jsx = false;
                prev_was_dot = false;
                continue;
            }
        }

        let ch = src[p..].chars().next().unwrap();
        out.push(ch);
        p += ch.len_utf8();
        prev_was_dot = b == b'.';
        can_start_jsx = matches!(
            b,
            b'(' | b'['
                | b'{'
                | b','
                | b';'
                | b'?'
                | b':'
                | b'='
                | b'!'
                | b'&'
                | b'|'
                | b'+'
                | b'-'
                | b'~'
                | b'^'
        );
    }

    if stop_brace.is_some() {
        return Err(format!("unclosed '{{' starting before byte {start}"));
    }
    Ok((out, p))
}

fn try_normalize_jsx_element(src: &str, start: usize) -> Result<Option<(String, usize)>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if start + 1 >= len || bytes[start] != b'<' {
        return Ok(None);
    }
    // JSX Fragment `<>...</>`
    if bytes[start + 1] == b'>' {
        let Some((children_out, after_close)) = try_normalize_jsx_children(src, start + 2, "")?
        else {
            return Ok(None);
        };
        return Ok(Some((format!("<>{children_out}"), after_close)));
    }
    if !is_ident_start(bytes[start + 1]) {
        return Ok(None);
    }

    let mut tag_end = start + 2;
    while tag_end < len
        && (is_ident_continue(bytes[tag_end]) || bytes[tag_end] == b'-' || bytes[tag_end] == b'.')
    {
        tag_end += 1;
    }
    let tag = &src[start + 1..tag_end];
    let mut open_out = src[start..tag_end].to_owned();
    let mut p = tag_end;
    let mut attr_count = 0usize;

    loop {
        let ws_start = p;
        while p < len && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        open_out.push_str(&src[ws_start..p]);
        if p >= len {
            return Ok(None);
        }
        if src[p..].starts_with("/>") {
            open_out.push_str("/>");
            return Ok(Some((open_out, p + 2)));
        }
        if bytes[p] == b'>' {
            // Disambiguate generic function type `<T>(x: T) => T` from `<Tag>...</Tag>`
            if attr_count == 0 {
                let after_gt = src[p + 1..].trim_start();
                if after_gt.starts_with('(') {
                    let lp = len - after_gt.len();
                    if let Ok(rp) = find_matching_delim(src, lp, b'(', b')') {
                        let after_rp = src[rp + 1..].trim_start();
                        if after_rp.starts_with("=>") || after_rp.starts_with(':') {
                            return Ok(None);
                        }
                    }
                }
            }
            open_out.push('>');
            let Some((children_out, after_close)) = try_normalize_jsx_children(src, p + 1, tag)?
            else {
                return Ok(None);
            };
            open_out.push_str(&children_out);
            return Ok(Some((open_out, after_close)));
        }
        if bytes[p] == b'{' {
            let Ok((inner, close_br)) = normalize_ts_segment(src, p + 1, Some(b'}')) else {
                return Ok(None);
            };
            open_out.push('{');
            open_out.push_str(&inner);
            open_out.push('}');
            p = close_br + 1;
            attr_count += 1;
            continue;
        }
        if !is_ident_start(bytes[p]) {
            return Ok(None);
        }
        let attr_start = p;
        p += 1;
        while p < len && (is_ident_continue(bytes[p]) || bytes[p] == b'-' || bytes[p] == b':') {
            p += 1;
        }
        let attr_name = &src[attr_start..p];
        open_out.push_str(attr_name);
        let ws2_start = p;
        while p < len && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if attr_name == "extends"
            && p < len
            && bytes[p] != b'='
            && bytes[p] != b'>'
            && !src[p..].starts_with("/>")
        {
            return Ok(None);
        }
        open_out.push_str(&src[ws2_start..p]);
        if p < len && bytes[p] == b'=' {
            open_out.push('=');
            p += 1;
            let ws3_start = p;
            while p < len && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            open_out.push_str(&src[ws3_start..p]);
            if p >= len {
                return Ok(None);
            }
            if bytes[p] == b'{' {
                let Ok((inner, close_br)) = normalize_ts_segment(src, p + 1, Some(b'}')) else {
                    return Ok(None);
                };
                open_out.push('{');
                open_out.push_str(&inner);
                open_out.push('}');
                p = close_br + 1;
            } else if bytes[p] == b'"' || bytes[p] == b'\'' {
                let Ok(end_s) = skip_string_or_comment(src, p) else {
                    return Ok(None);
                };
                open_out.push_str(&src[p..end_s]);
                p = end_s;
            } else {
                return Ok(None);
            }
        }
        attr_count += 1;
    }
}

fn try_normalize_jsx_children(
    src: &str,
    mut pos: usize,
    tag: &str,
) -> Result<Option<(String, usize)>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let close_prefix = format!("</{tag}");

    while pos < len {
        if src[pos..].starts_with(&close_prefix) {
            let mut q = pos + close_prefix.len();
            while q < len && bytes[q].is_ascii_whitespace() {
                q += 1;
            }
            if q < len && bytes[q] == b'>' {
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
                return Ok(Some((out, q + 1)));
            }
        }
        if !tag.is_empty() && src[pos..].starts_with("</") {
            return Ok(None);
        }
        if src[pos..].starts_with("<!--") {
            let Some(end_c) = src[pos + 4..].find("-->") else {
                return Ok(None);
            };
            pos += 4 + end_c + 3;
            continue;
        }
        if bytes[pos] == b'<' {
            let Some((child_jsx, next_pos)) = try_normalize_jsx_element(src, pos)? else {
                return Ok(None);
            };
            out.push_str(&child_jsx);
            pos = next_pos;
            continue;
        }
        if bytes[pos] == b'{' {
            let Ok((inner, close_br)) = normalize_ts_segment(src, pos + 1, Some(b'}')) else {
                return Ok(None);
            };
            out.push('{');
            out.push_str(&inner);
            out.push('}');
            pos = close_br + 1;
            continue;
        }

        let text_start = pos;
        while pos < len && bytes[pos] != b'<' && bytes[pos] != b'{' {
            pos += 1;
        }
        let raw_text = &src[text_start..pos];
        if let Some(cleaned) = clean_jsx_text_literal(raw_text) {
            out.push_str("{\"");
            for ch in cleaned.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    other => out.push(other),
                }
            }
            out.push_str("\"}");
        } else {
            out.push_str(raw_text);
        }
    }
    Ok(None)
}

fn clean_jsx_text_literal(raw: &str) -> Option<String> {
    if !raw.contains('\n') && !raw.contains('\r') {
        if raw.trim().is_empty() {
            return None;
        }
        return Some(decode_jsx_entities(raw));
    }
    let raw_lf = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = raw_lf.split('\n').collect();
    let mut parts = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let mut s = *line;
        if idx > 0 {
            s = s.trim_start_matches([' ', '\t']);
        }
        if idx + 1 < lines.len() {
            s = s.trim_end_matches([' ', '\t']);
        }
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(decode_jsx_entities(&parts.join(" ")))
    }
}

fn decode_jsx_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", "\u{00a0}")
}
