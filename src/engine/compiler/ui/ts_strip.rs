//! Pure-Rust TypeScript type stripper for plain-JS ablation comparisons (`--strip-types`).
//!
//! Removes `interface` blocks, `type` aliases, `: Type` annotations on variables/parameters/returns,
//! generic `<T>` parameter/call lists, `readonly` modifiers, and `as Type` assertions while
//! preserving string/template literals, comments, ternary `? :`, and object literal `{ k: v }`.

use super::scan::{find_matching_delim, is_ident_continue, is_ident_start, skip_string_or_comment};

pub(super) fn strip_typescript_types(src: &str) -> Result<String, String> {
    let pass1 = strip_type_and_interface_decls(src)?;
    strip_inline_annotations(&pass1)
}

fn strip_type_and_interface_decls(src: &str) -> Result<String, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut p = 0usize;

    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            out.push_str(&src[p..next]);
            p = next;
            continue;
        }
        let prev = if p > 0 { bytes[p - 1] } else { b'\n' };
        if !is_ident_continue(prev) {
            let mut kw_pos = p;
            if src[kw_pos..].starts_with("export")
                && bytes
                    .get(kw_pos + "export".len())
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                kw_pos += "export".len();
                while kw_pos < len && bytes[kw_pos].is_ascii_whitespace() {
                    kw_pos += 1;
                }
            }
            // `[export] interface Name ... { ... }`
            if src[kw_pos..].starts_with("interface")
                && bytes
                    .get(kw_pos + "interface".len())
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                let mut q = kw_pos + "interface".len();
                while q < len && bytes[q] != b'{' {
                    let nq = skip_string_or_comment(src, q)?;
                    q = if nq != q { nq } else { q + 1 };
                }
                if q < len && bytes[q] == b'{' {
                    let close = find_matching_delim(src, q, b'{', b'}')?;
                    p = close + 1;
                    continue;
                }
            }
            // `[export] type Name ... = ...;`
            if src[kw_pos..].starts_with("type")
                && bytes
                    .get(kw_pos + "type".len())
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                let after = src[kw_pos + "type".len()..].trim_start();
                if after.as_bytes().first().is_some_and(|&b| is_ident_start(b)) {
                    let mut q = kw_pos + "type".len();
                    let mut par = 0i32;
                    let mut br = 0i32;
                    let mut bk = 0i32;
                    let mut ang = 0i32;
                    let mut saw_eq = false;
                    while q < len {
                        let nq = skip_string_or_comment(src, q)?;
                        if nq != q {
                            q = nq;
                            continue;
                        }
                        let cq = bytes[q];
                        match cq {
                            b'(' => par += 1,
                            b')' => par = (par - 1).max(0),
                            b'{' => br += 1,
                            b'}' => br = (br - 1).max(0),
                            b'[' => bk += 1,
                            b']' => bk = (bk - 1).max(0),
                            b'<' if !saw_eq => ang += 1,
                            b'>' if !saw_eq && ang > 0 => ang -= 1,
                            b'=' if par == 0 && br == 0 && bk == 0 && ang == 0 => {
                                saw_eq = true;
                            }
                            b';' if saw_eq && par == 0 && br == 0 && bk == 0 => {
                                q += 1;
                                break;
                            }
                            _ => {}
                        }
                        q += 1;
                    }
                    if saw_eq {
                        p = q;
                        continue;
                    }
                }
            }
        }
        let ch = src[p..].chars().next().unwrap();
        out.push(ch);
        p += ch.len_utf8();
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BraceKind {
    Block,
    ObjectOrPattern,
}

fn strip_inline_annotations(src: &str) -> Result<String, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut p = 0usize;
    let mut brace_stack: Vec<BraceKind> = Vec::new();
    let mut ternary_depth: usize = 0;
    let mut in_param_parens: usize = 0;
    let mut in_var_decl = false;

    while p < len {
        // Handle template literals recursively so `${x as number}` inside `` `...` `` is stripped too!
        if bytes[p] == b'`' {
            out.push('`');
            p += 1;
            while p < len && bytes[p] != b'`' {
                if bytes[p] == b'\\' {
                    let ch = src[p..].chars().next().unwrap();
                    out.push(ch);
                    p += ch.len_utf8();
                    if p < len {
                        let ch2 = src[p..].chars().next().unwrap();
                        out.push(ch2);
                        p += ch2.len_utf8();
                    }
                    continue;
                }
                if bytes[p] == b'$' && p + 1 < len && bytes[p + 1] == b'{' {
                    let close = find_matching_delim(src, p + 1, b'{', b'}')?;
                    out.push_str("${");
                    out.push_str(&strip_inline_annotations(&src[p + 2..close])?);
                    out.push('}');
                    p = close + 1;
                    continue;
                }
                let ch = src[p..].chars().next().unwrap();
                out.push(ch);
                p += ch.len_utf8();
            }
            if p < len {
                out.push('`');
                p += 1;
            }
            continue;
        }
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            out.push_str(&src[p..next]);
            p = next;
            continue;
        }

        let ch = bytes[p];
        if is_ident_start(ch) {
            let prev = if p > 0 { bytes[p - 1] } else { 0 };
            let mut end = p + 1;
            while end < len && is_ident_continue(bytes[end]) {
                end += 1;
            }
            let word = &src[p..end];
            if prev != b'.' {
                if word == "const" || word == "let" || word == "var" {
                    in_var_decl = true;
                    out.push_str(word);
                    p = end;
                    continue;
                }
                if word == "readonly" && bytes.get(end).is_some_and(|b| b.is_ascii_whitespace()) {
                    p = end + 1;
                    continue;
                }
                if word == "as"
                    && p > 0
                    && bytes[p - 1].is_ascii_whitespace()
                    && bytes.get(end).is_some_and(|b| b.is_ascii_whitespace())
                {
                    let type_end = scan_type_expr_end(src, end, false)?;
                    p = type_end;
                    continue;
                }
                if word == "function" {
                    out.push_str(word);
                    p = end;
                    // Copy optional space + function name, strip `<Generics>`, then mark parameter `(`!
                    while p < len && bytes[p].is_ascii_whitespace() {
                        out.push(char::from(bytes[p]));
                        p += 1;
                    }
                    if p < len && is_ident_start(bytes[p]) {
                        while p < len && is_ident_continue(bytes[p]) {
                            out.push(char::from(bytes[p]));
                            p += 1;
                        }
                    }
                    while p < len && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                    if p < len && bytes[p] == b'<' {
                        p = find_matching_delim(src, p, b'<', b'>')? + 1;
                        while p < len && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                    }
                    continue;
                }
            }

            out.push_str(word);
            p = end;
            // Strip call/constructor generic `<T>(...)` right after identifier (e.g. `new Array<T>(...)`, `foo<Bar>(...)`)
            let mut ws = p;
            while ws < len && (bytes[ws] == b' ' || bytes[ws] == b'\t') {
                ws += 1;
            }
            if ws < len
                && bytes[ws] == b'<'
                && let Some(after_gen) = try_skip_call_type_args(src, ws)
            {
                p = after_gen;
            }
            continue;
        }

        match ch {
            b'(' => {
                // Check if this `(` is a function parameter list (preceded by `function name` or followed by `): Ret =>` / `) =>`)
                let is_fn_params = is_parameter_paren(src, p);
                if is_fn_params {
                    in_param_parens += 1;
                }
                out.push('(');
                p += 1;
            }
            b')' => {
                out.push(')');
                p += 1;
                if in_param_parens > 0 {
                    in_param_parens -= 1;
                    // Check for optional `: ReturnType` before `{` or `=>`!
                    let mut q = p;
                    while q < len && bytes[q].is_ascii_whitespace() {
                        q += 1;
                    }
                    if q < len && bytes[q] == b':' {
                        let ret_end = scan_return_type_end(src, q + 1)?;
                        if let Some(re) = ret_end {
                            p = re;
                        }
                    }
                }
            }
            b'?' if in_param_parens > 0 => {
                // Optional parameter `x?: number` or `x?)` or `x?,`
                let mut q = p + 1;
                while q < len && bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
                if q < len && matches!(bytes[q], b':' | b',' | b')' | b'=') {
                    p += 1;
                } else {
                    ternary_depth += 1;
                    out.push('?');
                    p += 1;
                }
            }
            b'?' => {
                let next_b = bytes.get(p + 1).copied().unwrap_or(0);
                if next_b != b'.' && next_b != b'?' {
                    ternary_depth += 1;
                }
                out.push('?');
                p += 1;
            }
            b':' => {
                let in_obj = brace_stack.last() == Some(&BraceKind::ObjectOrPattern);
                if ternary_depth > 0 && in_param_parens == 0 && !in_var_decl {
                    ternary_depth -= 1;
                    out.push(':');
                    p += 1;
                } else if in_param_parens > 0 || (in_var_decl && !in_obj) {
                    let tend = scan_type_expr_end(src, p + 1, in_param_parens > 0)?;
                    p = tend;
                } else {
                    out.push(':');
                    p += 1;
                }
            }
            b'=' => {
                in_var_decl = false;
                out.push('=');
                p += 1;
            }
            b';' => {
                in_var_decl = false;
                ternary_depth = 0;
                out.push(';');
                p += 1;
            }
            b'{' => {
                let prev_non_ws = out.trim_end().as_bytes().last().copied().unwrap_or(0);
                let kind = if matches!(prev_non_ws, b'=' | b':' | b'(' | b',' | b'[')
                    || out.trim_end().ends_with("return")
                {
                    BraceKind::ObjectOrPattern
                } else {
                    BraceKind::Block
                };
                brace_stack.push(kind);
                out.push('{');
                p += 1;
            }
            b'}' => {
                brace_stack.pop();
                out.push('}');
                p += 1;
            }
            b'<' => {
                if let Some(after_gen) = try_skip_call_type_args(src, p) {
                    let mut lp = after_gen;
                    while lp < len && bytes[lp].is_ascii_whitespace() {
                        lp += 1;
                    }
                    if lp < len && bytes[lp] == b'(' && is_parameter_paren(src, lp) {
                        p = lp;
                        continue;
                    }
                }
                out.push('<');
                p += 1;
            }
            _ => {
                let ch_u = src[p..].chars().next().unwrap();
                out.push(ch_u);
                p += ch_u.len_utf8();
            }
        }
    }

    Ok(out)
}

fn try_skip_call_type_args(src: &str, open_ang: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut depth = 1i32;
    let mut p = open_ang + 1;
    while p < bytes.len() && depth > 0 {
        let ch = bytes[p];
        if matches!(ch, b';' | b'\n') {
            return None;
        }
        if ch == b'<' {
            depth += 1;
        } else if ch == b'>' {
            if p > 0 && bytes[p - 1] == b'=' {
                // `=>` inside `<(...) => ...>`
                p += 1;
                continue;
            }
            depth -= 1;
            if depth == 0 {
                let mut after = p + 1;
                while after < bytes.len() && (bytes[after] == b' ' || bytes[after] == b'\t') {
                    after += 1;
                }
                if after < bytes.len() && bytes[after] == b'(' {
                    return Some(p + 1);
                }
                return None;
            }
        }
        p += 1;
    }
    None
}

fn is_parameter_paren(src: &str, open_paren: usize) -> bool {
    let before = src[..open_paren].trim_end();
    // Preceded by `function` or `function foo`
    if before.ends_with("function") {
        return true;
    }
    // Check if after matching `)` we have `: Type =>`, `=>`, or `: Type {` (and not `if (...) {` / `while (...) {` / `for (...) {` / `switch (...) {` / `catch (...) {`)
    let ib = before.as_bytes();
    let mut id_start = ib.len();
    while id_start > 0 && is_ident_continue(ib[id_start - 1]) {
        id_start -= 1;
    }
    let last_word = &before[id_start..];
    if matches!(last_word, "if" | "for" | "while" | "switch" | "catch") {
        return false;
    }
    if !last_word.is_empty() {
        let before_word = before[..id_start].trim_end();
        if before_word.ends_with("function") {
            return true;
        }
    }
    let Ok(close_p) = find_matching_delim(src, open_paren, b'(', b')') else {
        return false;
    };
    let after = src[close_p + 1..].trim_start();
    if after.starts_with("=>") {
        return true;
    }
    if let Some(after_colon) = after.strip_prefix(':')
        && let Ok(Some(re)) = scan_return_type_end(after_colon, 0)
    {
        let tail = after_colon[re..].trim_start();
        if tail.starts_with("=>") || tail.starts_with('{') {
            return true;
        }
    }
    false
}

fn scan_return_type_end(src: &str, start: usize) -> Result<Option<usize>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut p = start;
    let mut par = 0i32;
    let mut bk = 0i32;
    let mut ang = 0i32;

    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        let ch = bytes[p];
        match ch {
            b'(' => par += 1,
            b')' => {
                if par == 0 {
                    return Ok(None);
                }
                par -= 1;
            }
            b'[' => bk += 1,
            b']' => bk = (bk - 1).max(0),
            b'<' => ang += 1,
            b'>' if p == 0 || bytes[p - 1] != b'=' => ang = (ang - 1).max(0),
            b'=' if par == 0 && bk == 0 && ang == 0 && bytes.get(p + 1) == Some(&b'>') => {
                return Ok(Some(p));
            }
            b'{' if par == 0 && bk == 0 && ang == 0 => {
                // Distinguish object return type `: { a: number; b: string } {` from function body `{`!
                let close_br = find_matching_delim(src, p, b'{', b'}')?;
                let after_br = src[close_br + 1..].trim_start();
                if after_br.starts_with('{') || after_br.starts_with("=>") {
                    p = close_br + 1;
                    continue;
                }
                return Ok(Some(p));
            }
            b'{' => {
                p = find_matching_delim(src, p, b'{', b'}')?;
            }
            b';' if par == 0 && bk == 0 && ang == 0 => return Ok(None),
            _ => {}
        }
        p += 1;
    }
    Ok(None)
}

fn scan_type_expr_end(src: &str, mut p: usize, in_params: bool) -> Result<usize, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    while p < len && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut ang = 0i32;

    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        let ch = bytes[p];
        match ch {
            b'(' => par += 1,
            b')' => {
                if par == 0 && br == 0 && bk == 0 && ang == 0 {
                    return Ok(p);
                }
                par = (par - 1).max(0);
            }
            b'{' => br += 1,
            b'}' => {
                if par == 0 && br == 0 && bk == 0 && ang == 0 {
                    return Ok(p);
                }
                br = (br - 1).max(0);
            }
            b'[' => bk += 1,
            b']' => {
                if par == 0 && br == 0 && bk == 0 && ang == 0 {
                    return Ok(p);
                }
                bk = (bk - 1).max(0);
            }
            b'<' => ang += 1,
            b'>' => {
                if p > 0 && bytes[p - 1] == b'=' {
                    // Arrow type `() => void` inside type annotation!
                    p += 1;
                    continue;
                }
                if ang > 0 {
                    ang -= 1;
                } else if par == 0 && br == 0 && bk == 0 {
                    return Ok(p);
                }
            }
            b',' | b';' if par == 0 && br == 0 && bk == 0 && ang == 0 => return Ok(p),
            b'=' if par == 0 && br == 0 && bk == 0 && ang == 0 => {
                if bytes.get(p + 1) == Some(&b'>') {
                    // Part of `() => Ret` function type!
                    p += 2;
                    continue;
                }
                return Ok(p);
            }
            b'\n' if !in_params && par == 0 && br == 0 && bk == 0 && ang == 0 => {
                let next_trimmed = src[p + 1..].trim_start();
                if !next_trimmed.starts_with('|') && !next_trimmed.starts_with('&') {
                    return Ok(p);
                }
            }
            _ => {}
        }
        p += 1;
    }
    Ok(p)
}
