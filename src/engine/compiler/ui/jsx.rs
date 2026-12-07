//! Declarative TSX parser and Perceus-UI Mount/Patch/SlotBank/Elm lowerer.

use oxide_core::FxHashMap;

use super::UiTarget;
use super::elm::{
    ALL_PATHS_DIRTY, ElmRegistry, LensPathKind, ScopeFocusBinding, erase_inline_focus_calls,
    extract_array_elem_type, resolve_focus_arg_expr, rewrite_tx_and_focus_exprs,
    transform_non_jsx_tx_calls_in_fn, try_lower_jsx_event_tx, try_unwrap_focus_call,
    unwrap_focus_or_draft_type,
};
use super::styles::{
    StyleTable, find_last_top_level_and, find_top_level_ternary, lower_class_terms_to_style_expr,
    parse_class_term, prescan_tw_variants, replace_hex_color_literals,
};
use super::tokens::{
    ParamSpec, TopLevelFn, err_at, expr_references_any, extract_local_names, find_matching_delim,
    is_ident_continue, is_ident_start, is_single_string_literal, is_valid_ident,
    parse_param_spec_list, safe_preview, scan_interfaces, scan_top_level_functions,
    skip_string_or_comment, split_top_level_args, strip_outer_parens, unquote_string_literal,
};

#[derive(Clone, Debug)]
struct JsxAttr {
    name: String,
    is_static_lit: bool,
    code: String,
    jsx_element: Option<Box<JsxNode>>,
}

#[derive(Clone, Debug)]
struct JsxElement {
    tag: String, // "" for `<>...</>` fragment
    attrs: Vec<JsxAttr>,
    children: Vec<JsxNode>,
    render_callback: Option<String>,
}

#[derive(Clone, Debug)]
enum JsxNode {
    Element(JsxElement),
    TextExpr { is_static_lit: bool, code: String },
}

#[derive(Clone, Debug)]
pub(super) struct ComponentParamAnalysis {
    pub has_explicit_slots: bool,
    pub has_explicit_ctx: bool,
    pub ctx_param_name: Option<String>,
    pub non_ctx_params: Vec<ParamSpec>,
    pub dynamic_vars: Vec<(String, String)>, // (bound_name, ts_type)
    /// `Some((param_ident, fields))` when single object-prop param `p: { a: T; ... }` is flattened to positional registers!
    pub flattened_props: Option<(String, Vec<(String, String)>)>,
    /// `Some((param_ident, inner_struct_type))` when component takes `(s: Focus<SubState>)`.
    pub primary_focus: Option<(String, String)>,
    pub uses_slot: bool,
}

pub(super) fn transform_module_ui(
    source: &str,
    style_table: &mut StyleTable,
    comp_registry: &mut FxHashMap<String, ComponentParamAnalysis>,
    elm: &mut ElmRegistry,
    fn_param_first_types: &mut FxHashMap<String, String>,
    fn_return_types: &mut FxHashMap<String, String>,
    target: UiTarget,
) -> Result<String, String> {
    prescan_tw_variants(source, style_table)?;
    let step1 = super::elm::transform_define_tx_in_module(source, elm)?;
    prescan_functions_and_views(
        &step1,
        comp_registry,
        elm,
        fn_param_first_types,
        fn_return_types,
    )?;

    let fns = scan_top_level_functions(&step1)?;
    if fns.is_empty() {
        return erase_inline_focus_calls(&step1);
    }

    let mut out = String::with_capacity(step1.len() + 2048);
    let mut cursor = 0usize;
    for f in &fns {
        out.push_str(&erase_inline_focus_calls(&step1[cursor..f.fn_start])?);
        let body_src = &step1[f.body_open + 1..f.body_close];
        let head = step1[f.fn_start..f.body_open]
            .trim_start()
            .strip_prefix("export")
            .map(|r| r.trim_start())
            .unwrap_or(&step1[f.fn_start..f.body_open]);

        if comp_registry.contains_key(&f.fn_name)
            && let Some(lowered) =
                lower_jsx_view_function(f, head, body_src, style_table, comp_registry, elm, target)?
        {
            out.push_str(&lowered);
            cursor = f.body_close + 1;
            continue;
        }

        // Non-JSX function (e.g. `subscriptions(s: Focus<AppState>, sub: SubBuilder)`):
        // lower any `$tx(...)`, `bindTx(...)`, or `$focus(...)` inside its body!
        if body_src.contains("$tx") || body_src.contains("bindTx") || body_src.contains("$focus") {
            let params = parse_param_spec_list(&f.params_str)?;
            let mut extra_decls = Vec::new();
            let empty_focus = FxHashMap::default();
            let lowered_body = transform_non_jsx_tx_calls_in_fn(
                &f.fn_name,
                &params,
                body_src,
                "-1",
                &[],
                &empty_focus,
                elm,
                &mut extra_decls,
            )?;
            let clean_head = replace_focus_types_in_fn_header(&step1[f.fn_start..f.body_open]);
            if !extra_decls.is_empty() {
                out.push_str(&extra_decls.join("\n"));
                out.push('\n');
            }
            out.push_str(&clean_head);
            out.push('{');
            out.push_str(&lowered_body);
            out.push('}');
            cursor = f.body_close + 1;
            continue;
        }

        out.push_str(&step1[f.fn_start..=f.body_close]);
        cursor = f.body_close + 1;
    }
    out.push_str(&erase_inline_focus_calls(&step1[cursor..])?);
    Ok(out)
}

/// Rewrites `Focus<Inner>` -> `Inner` in function parameter headers so QuickJS-Oxide's
/// TypeScript compiler sees the concrete `PackedStruct` schema (`TsTypeHint::Struct`)
/// and lowers field reads directly to `PackedGetSlot` (`TREE_BORROW`).
fn replace_focus_types_in_fn_header(header: &str) -> String {
    let bytes = header.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut p = 0usize;
    while p < len {
        if let Ok(next) = skip_string_or_comment(header, p)
            && next != p
        {
            out.push_str(&header[p..next]);
            p = next;
            continue;
        }
        let prev = if p > 0 { bytes[p - 1] } else { 0 };
        if !is_ident_continue(prev) && header[p..].starts_with("Focus") {
            let mut q = p + "Focus".len();
            while q < len && bytes[q].is_ascii_whitespace() {
                q += 1;
            }
            if q < len
                && bytes[q] == b'<'
                && let Ok(close) = find_matching_delim(header, q, b'<', b'>')
            {
                let inner = header[q + 1..close].trim();
                out.push_str(&replace_focus_types_in_fn_header(inner));
                p = close + 1;
                continue;
            }
        }
        let ch = header[p..].chars().next().unwrap();
        out.push(ch);
        p += ch.len_utf8();
    }
    out
}

fn prescan_functions_and_views(
    source: &str,
    comp_registry: &mut FxHashMap<String, ComponentParamAnalysis>,
    elm: &ElmRegistry,
    fn_param_first_types: &mut FxHashMap<String, String>,
    fn_return_types: &mut FxHashMap<String, String>,
) -> Result<(), String> {
    let fns = scan_top_level_functions(source)?;
    for f in fns {
        let specs = parse_param_spec_list(&f.params_str)?;
        if let Some(first) = specs.first()
            && let Some(ty) = &first.type_ann
        {
            fn_param_first_types.insert(f.fn_name.clone(), ty.clone());
        }
        if let Some(rty) = &f.return_type {
            fn_return_types.insert(f.fn_name.clone(), rty.clone());
        }
        let body_src = &source[f.body_open + 1..f.body_close];
        if has_jsx_return(body_src) {
            let analysis = analyze_component_params(&specs, body_src, elm);
            comp_registry.insert(f.fn_name, analysis);
        }
    }
    Ok(())
}

fn has_jsx_return(body_src: &str) -> bool {
    find_jsx_return_in_body(body_src).is_some()
}

struct JsxReturnSpan {
    ret_start: usize,
    jsx_start: usize,
    has_paren: bool,
}

fn find_jsx_return_in_body(body_src: &str) -> Option<JsxReturnSpan> {
    let bytes = body_src.as_bytes();
    let len = bytes.len();
    let mut p = 0usize;
    let mut brace_depth = 0i32;

    while p < len {
        if let Ok(next) = skip_string_or_comment(body_src, p)
            && next != p
        {
            p = next;
            continue;
        }
        match bytes[p] {
            b'{' => {
                brace_depth += 1;
                p += 1;
                continue;
            }
            b'}' => {
                brace_depth = (brace_depth - 1).max(0);
                p += 1;
                continue;
            }
            _ => {}
        }
        if brace_depth == 0 && body_src[p..].starts_with("return") {
            let prev = if p > 0 { bytes[p - 1] } else { b'\n' };
            let after_ret = p + "return".len();
            if !is_ident_continue(prev)
                && bytes
                    .get(after_ret)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(' || *b == b'<')
            {
                let mut q = after_ret;
                while q < len && bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
                let mut has_paren = false;
                if q < len && bytes[q] == b'(' {
                    has_paren = true;
                    q += 1;
                    while q < len && bytes[q].is_ascii_whitespace() {
                        q += 1;
                    }
                }
                if q < len && bytes[q] == b'<' {
                    return Some(JsxReturnSpan {
                        ret_start: p,
                        jsx_start: q,
                        has_paren,
                    });
                }
            }
        }
        let ch = body_src[p..].chars().next().unwrap();
        p += ch.len_utf8();
    }
    None
}

fn analyze_component_params(
    specs: &[ParamSpec],
    body_src: &str,
    elm: &ElmRegistry,
) -> ComponentParamAnalysis {
    let has_explicit_slots = specs.iter().any(|s| s.name == "nb" || s.name == "qb");
    let ctx_spec = specs.iter().find(|s| s.name == "ctx" || s.name == "_ctx");
    let has_explicit_ctx = ctx_spec.is_some();
    let ctx_param_name = ctx_spec.map(|s| s.name.clone());
    let non_ctx_params: Vec<ParamSpec> = specs
        .iter()
        .filter(|s| !matches!(s.name.as_str(), "ctx" | "_ctx" | "nb" | "qb" | "sb"))
        .cloned()
        .collect();

    let mut dynamic_vars = Vec::new();
    for s in &non_ctx_params {
        let ty = s
            .type_ann
            .as_deref()
            .and_then(unwrap_focus_or_draft_type)
            .or(s.type_ann.as_deref())
            .unwrap_or("unknown");
        for bn in &s.bound_names {
            dynamic_vars.push((bn.clone(), ty.to_owned()));
        }
    }

    // Check if single non-destructured parameter is `Focus<StructName>`
    let mut primary_focus = None;
    let mut flattened_props = None;
    if !has_explicit_slots && !has_explicit_ctx && non_ctx_params.len() == 1 {
        let p0 = &non_ctx_params[0];
        if !p0.is_destructured
            && let Some(raw_ty) = &p0.type_ann
        {
            if let Some(inner) = unwrap_focus_or_draft_type(raw_ty) {
                primary_focus = Some((p0.name.clone(), inner.to_owned()));
            } else {
                // Check if inline object literal type `{ a: number; b: string }` or `*Props` interface
                // that is only accessed as `p0.<field>` inside `body_src`!
                let fields_opt = if raw_ty.trim().starts_with('{') && raw_ty.trim().ends_with('}') {
                    Some(parse_inline_obj_type_fields(raw_ty.trim()))
                } else if raw_ty.trim().ends_with("Props") {
                    elm.interfaces.get(raw_ty.trim()).cloned()
                } else {
                    None
                };
                if let Some(fields) = fields_opt
                    && !fields.is_empty()
                    && fields.len() <= 8
                    && is_param_only_used_for_member_reads(body_src, &p0.name, &fields)
                {
                    flattened_props = Some((p0.name.clone(), fields));
                }
            }
        }
    }

    let uses_slot = body_src.contains("<Slot");
    ComponentParamAnalysis {
        has_explicit_slots,
        has_explicit_ctx,
        ctx_param_name,
        non_ctx_params,
        dynamic_vars,
        flattened_props,
        primary_focus,
        uses_slot,
    }
}

fn parse_inline_obj_type_fields(raw_obj_ty: &str) -> Vec<(String, String)> {
    let synthetic = format!("interface __Inline {raw_obj_ty}");
    let mut map = FxHashMap::default();
    if scan_interfaces(&synthetic, &mut map).is_ok()
        && let Some(fields) = map.remove("__Inline")
    {
        return fields;
    }
    Vec::new()
}

/// Ensures `param_name` only appears as `param_name.<known_field>` in `body_src` before flattening ABI.
fn is_param_only_used_for_member_reads(
    body_src: &str,
    param_name: &str,
    fields: &[(String, String)],
) -> bool {
    let bytes = body_src.as_bytes();
    let len = bytes.len();
    let mut p = 0usize;
    while p < len {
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
                    && let Ok(close) = find_matching_delim(body_src, p + 1, b'{', b'}')
                {
                    if !is_param_only_used_for_member_reads(
                        &body_src[p + 2..close],
                        param_name,
                        fields,
                    ) {
                        return false;
                    }
                    p = close + 1;
                    continue;
                }
                p += 1;
            }
            p = (p + 1).min(len);
            continue;
        }
        if let Ok(next) = skip_string_or_comment(body_src, p)
            && next != p
        {
            p = next;
            continue;
        }
        if is_ident_start(bytes[p]) {
            let prev_non_ws = body_src[..p]
                .trim_end()
                .as_bytes()
                .last()
                .copied()
                .unwrap_or(0);
            let mut end = p + 1;
            while end < len && is_ident_continue(bytes[end]) {
                end += 1;
            }
            let word = &body_src[p..end];
            if word == param_name && prev_non_ws != b'.' {
                // Must not be an object key `{ p: ... }` unless followed by `.field`
                let after = &body_src[end..];
                if let Some(after_dot) = after.strip_prefix('.') {
                    let ab = after_dot.as_bytes();
                    let mut fe = 0usize;
                    while fe < ab.len() && is_ident_continue(ab[fe]) {
                        fe += 1;
                    }
                    let fname = &after_dot[..fe];
                    if !fields.iter().any(|(f, _)| f == fname) {
                        return false;
                    }
                } else {
                    return false;
                }
            }
            p = end;
            continue;
        }
        p += 1;
    }
    true
}

fn rewrite_flattened_prop_accesses(
    src: &str,
    param_name: &str,
    fields: &[(String, String)],
) -> String {
    let mut current = src.to_owned();
    for (fname, _) in fields {
        let needle = format!("{param_name}.{fname}");
        let replacement = format!("__p_{fname}");
        current = replace_member_access(&current, &needle, &replacement);
    }
    current
}

fn replace_member_access(src: &str, needle: &str, replacement: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut p = 0usize;
    while p < len {
        if bytes[p] == b'`' {
            out.push('`');
            p += 1;
            while p < len && bytes[p] != b'`' {
                if bytes[p] == b'\\' {
                    let c1 = src[p..].chars().next().unwrap();
                    out.push(c1);
                    p += c1.len_utf8();
                    if p < len {
                        let c2 = src[p..].chars().next().unwrap();
                        out.push(c2);
                        p += c2.len_utf8();
                    }
                    continue;
                }
                if bytes[p] == b'$'
                    && p + 1 < len
                    && bytes[p + 1] == b'{'
                    && let Ok(close) = find_matching_delim(src, p + 1, b'{', b'}')
                {
                    out.push_str("${");
                    out.push_str(&replace_member_access(
                        &src[p + 2..close],
                        needle,
                        replacement,
                    ));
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
        if let Ok(next) = skip_string_or_comment(src, p)
            && next != p
        {
            out.push_str(&src[p..next]);
            p = next;
            continue;
        }
        if src[p..].starts_with(needle) {
            let prev = if p > 0 { bytes[p - 1] } else { 0 };
            let after = bytes.get(p + needle.len()).copied().unwrap_or(0);
            if !is_ident_continue(prev) && prev != b'.' && !is_ident_continue(after) {
                out.push_str(replacement);
                p += needle.len();
                continue;
            }
        }
        let ch = src[p..].chars().next().unwrap();
        out.push(ch);
        p += ch.len_utf8();
    }
    out
}

// ---------------------------------------------------------------------------
// Recursive-Descent JSX Parser (`<>`, `<View>`, `<Show>`, `{cond && <El/>}`, `.map`, etc.)
// ---------------------------------------------------------------------------

fn classify_expr_static(expr: &str) -> bool {
    let e = expr.trim();
    if matches!(e, "true" | "false") || is_single_string_literal(e) {
        return true;
    }
    // Numeric literal `-123`, `3.14`, `0xff00ff`
    let num_s = e.strip_prefix('-').unwrap_or(e);
    if !num_s.is_empty()
        && (num_s
            .strip_prefix("0x")
            .or_else(|| num_s.strip_prefix("0X"))
            .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
            || num_s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
    {
        return true;
    }
    // SCREAMING_SNAKE_CASE constant
    let nb = e.as_bytes();
    !nb.is_empty()
        && nb[0].is_ascii_uppercase()
        && nb[1..]
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn parse_jsx_at(src: &str, start_idx: usize) -> Result<(JsxElement, usize), String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut pos = start_idx;

    fn skip_ws(src: &str, pos: &mut usize) {
        let b = src.as_bytes();
        while *pos < b.len() && b[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
    }

    fn read_jsx_ident(src: &str, pos: &mut usize) -> Result<String, String> {
        let b = src.as_bytes();
        if *pos >= b.len() || !is_ident_start(b[*pos]) {
            let preview = safe_preview(src, *pos, 40);
            return Err(err_at(
                src,
                *pos,
                format!("expected JSX identifier near `{preview}`"),
            ));
        }
        let start = *pos;
        *pos += 1;
        while *pos < b.len() && (is_ident_continue(b[*pos]) || b[*pos] == b'-') {
            *pos += 1;
        }
        Ok(src[start..*pos].to_owned())
    }

    fn parse_element_inner(src: &str, pos: &mut usize, len: usize) -> Result<JsxElement, String> {
        skip_ws(src, pos);
        let bytes = src.as_bytes();
        if *pos >= len || bytes[*pos] != b'<' {
            return Err(err_at(src, *pos, "expected `<`"));
        }
        // Check Fragment `<>...</>`
        if *pos + 1 < len && bytes[*pos + 1] == b'>' {
            *pos += 2;
            let (children, _) = parse_children_inner(src, pos, len, "")?;
            return Ok(JsxElement {
                tag: String::new(),
                attrs: Vec::new(),
                children,
                render_callback: None,
            });
        }
        *pos += 1;
        let tag = read_jsx_ident(src, pos)?;
        let mut attrs = Vec::new();
        while *pos < len {
            skip_ws(src, pos);
            if src[*pos..].starts_with("/>") {
                *pos += 2;
                return Ok(JsxElement {
                    tag,
                    attrs,
                    children: Vec::new(),
                    render_callback: None,
                });
            }
            if bytes[*pos] == b'>' {
                *pos += 1;
                break;
            }
            let attr_name = read_jsx_ident(src, pos)?;
            skip_ws(src, pos);
            let mut is_static_lit = true;
            let mut code = "true".to_owned();
            let mut jsx_element = None;
            if *pos < len && bytes[*pos] == b'=' {
                *pos += 1;
                skip_ws(src, pos);
                if *pos < len && bytes[*pos] == b'{' {
                    let close_br = find_matching_delim(src, *pos, b'{', b'}')?;
                    let inner_expr = src[*pos + 1..close_br].trim();
                    *pos = close_br + 1;
                    let stripped = strip_outer_parens(inner_expr);
                    if stripped.starts_with('<') {
                        let mut sub_pos = 0usize;
                        let el = parse_element_inner(stripped, &mut sub_pos, stripped.len())?;
                        is_static_lit = false;
                        code = String::new();
                        jsx_element = Some(Box::new(JsxNode::Element(el)));
                    } else {
                        is_static_lit = classify_expr_static(inner_expr);
                        code = inner_expr.to_owned();
                    }
                } else if *pos < len && (bytes[*pos] == b'"' || bytes[*pos] == b'\'') {
                    let end_s = skip_string_or_comment(src, *pos)?;
                    code = src[*pos..end_s].to_owned();
                    *pos = end_s;
                    is_static_lit = true;
                } else {
                    return Err(format!(
                        "unexpected attribute value for `{attr_name}` in <{tag}>"
                    ));
                }
            }
            attrs.push(JsxAttr {
                name: attr_name,
                is_static_lit,
                code,
                jsx_element,
            });
        }

        let (children, render_callback) = parse_children_inner(src, pos, len, &tag)?;
        Ok(JsxElement {
            tag,
            attrs,
            children,
            render_callback,
        })
    }

    fn parse_children_inner(
        src: &str,
        pos: &mut usize,
        len: usize,
        tag: &str,
    ) -> Result<(Vec<JsxNode>, Option<String>), String> {
        let bytes = src.as_bytes();
        let mut children = Vec::new();
        let mut render_callback = None;
        let close_seq = format!("</{tag}>");

        while *pos < len {
            if src[*pos..].starts_with(&close_seq) {
                *pos += close_seq.len();
                return Ok((children, render_callback));
            }
            if !tag.is_empty() && src[*pos..].starts_with("</") {
                let preview = safe_preview(src, *pos, 32);
                return Err(err_at(
                    src,
                    *pos,
                    format!("mismatched closing tag in <{tag}>: got `{preview}`"),
                ));
            }
            if src[*pos..].starts_with("<!--") {
                if let Some(end_c) = src[*pos + 4..].find("-->") {
                    *pos += 4 + end_c + 3;
                } else {
                    return Err("unclosed JSX HTML comment".to_owned());
                }
                continue;
            }
            if bytes[*pos] == b'<' {
                let child_el = parse_element_inner(src, pos, len)?;
                children.push(JsxNode::Element(child_el));
                continue;
            }
            if bytes[*pos] == b'{' {
                let close_br = find_matching_delim(src, *pos, b'{', b'}')?;
                let raw_expr = src[*pos + 1..close_br].trim();
                *pos = close_br + 1;
                if raw_expr.is_empty() || is_comment_only(raw_expr) {
                    continue;
                }
                if (tag == "For" || tag == "Index") && render_callback.is_none() {
                    render_callback = Some(raw_expr.to_owned());
                } else if let Some((each_code, cb_code)) = try_split_inline_map(raw_expr) {
                    children.push(JsxNode::Element(JsxElement {
                        tag: "Index".to_owned(),
                        attrs: vec![JsxAttr {
                            name: "each".to_owned(),
                            is_static_lit: false,
                            code: each_code,
                            jsx_element: None,
                        }],
                        children: Vec::new(),
                        render_callback: Some(cb_code),
                    }));
                } else if let Some(desugared_show) = try_desugar_inline_conditional_jsx(raw_expr)? {
                    children.push(JsxNode::Element(desugared_show));
                } else {
                    children.push(JsxNode::TextExpr {
                        is_static_lit: classify_expr_static(raw_expr),
                        code: raw_expr.to_owned(),
                    });
                }
                continue;
            }

            let text_start = *pos;
            while *pos < len && bytes[*pos] != b'<' && bytes[*pos] != b'{' {
                *pos += 1;
            }
            let normalized = super::styles::normalize_class_string(&src[text_start..*pos]);
            if !normalized.is_empty() {
                let escaped = normalized.replace('\\', "\\\\").replace('"', "\\\"");
                children.push(JsxNode::TextExpr {
                    is_static_lit: true,
                    code: format!("\"{escaped}\""),
                });
            }
        }
        Err(format!("unclosed JSX tag <{tag}>"))
    }

    let root = parse_element_inner(src, &mut pos, len)?;
    Ok((root, pos))
}

fn is_comment_only(s: &str) -> bool {
    let mut p = 0usize;
    while p < s.len() {
        while p < s.len() && s.as_bytes()[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= s.len() {
            return true;
        }
        let Ok(next) = skip_string_or_comment(s, p) else {
            return false;
        };
        if next == p || s.as_bytes()[p] != b'/' {
            return false;
        }
        p = next;
    }
    true
}

fn try_split_inline_map(expr_raw: &str) -> Option<(String, String)> {
    let expr = strip_outer_parens(expr_raw);
    if !expr.ends_with(')') {
        return None;
    }
    let bytes = expr.as_bytes();
    let mut p = 0usize;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    while p < bytes.len() {
        if let Ok(next) = skip_string_or_comment(expr, p)
            && next != p
        {
            p = next;
            continue;
        }
        match bytes[p] {
            b'(' => par += 1,
            b')' => par = (par - 1).max(0),
            b'{' => br += 1,
            b'}' => br = (br - 1).max(0),
            b'[' => bk += 1,
            b']' => bk = (bk - 1).max(0),
            b'.' if par == 0 && br == 0 && bk == 0 && expr[p..].starts_with(".map(") => {
                if let Ok(close_map) = find_matching_delim(expr, p + 4, b'(', b')')
                    && close_map == expr.len() - 1
                {
                    let each_code = expr[..p].trim().to_owned();
                    let cb_code = expr[p + 5..close_map].trim().to_owned();
                    if !each_code.is_empty() && !cb_code.is_empty() {
                        return Some((each_code, cb_code));
                    }
                }
            }
            _ => {}
        }
        let ch = expr[p..].chars().next().unwrap();
        p += ch.len_utf8();
    }
    None
}

/// Desugars `{cond && <El/>}` and `{cond ? <A/> : <B/>}` into `<Show when={Boolean(cond)} [fallback={<B/>}]>`.
fn try_desugar_inline_conditional_jsx(expr_raw: &str) -> Result<Option<JsxElement>, String> {
    let s = strip_outer_parens(expr_raw);
    if let Some((cond, wt, wf)) = find_top_level_ternary(s)? {
        let wt_s = strip_outer_parens(&wt);
        let wf_s = strip_outer_parens(&wf);
        if wt_s.starts_with('<')
            && (wf_s.starts_with('<') || matches!(wf_s, "null" | "undefined" | "false"))
        {
            let (true_el, _) = parse_jsx_at(wt_s, 0)?;
            let mut attrs = vec![JsxAttr {
                name: "when".to_owned(),
                is_static_lit: false,
                code: format!("Boolean({cond})"),
                jsx_element: None,
            }];
            if wf_s.starts_with('<') {
                let (false_el, _) = parse_jsx_at(wf_s, 0)?;
                attrs.push(JsxAttr {
                    name: "fallback".to_owned(),
                    is_static_lit: false,
                    code: String::new(),
                    jsx_element: Some(Box::new(JsxNode::Element(false_el))),
                });
            }
            return Ok(Some(JsxElement {
                tag: "Show".to_owned(),
                attrs,
                children: vec![JsxNode::Element(true_el)],
                render_callback: None,
            }));
        }
    }
    if let Some((cond, rhs)) = find_last_top_level_and(s)? {
        let rhs_s = strip_outer_parens(&rhs);
        if rhs_s.starts_with('<') {
            let (true_el, _) = parse_jsx_at(rhs_s, 0)?;
            return Ok(Some(JsxElement {
                tag: "Show".to_owned(),
                attrs: vec![JsxAttr {
                    name: "when".to_owned(),
                    is_static_lit: false,
                    code: format!("Boolean({cond})"),
                    jsx_element: None,
                }],
                children: vec![JsxNode::Element(true_el)],
                render_callback: None,
            }));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Subtree Compilation (`<View>`, `<Show>`, `<Switch>`, `<For>`, `<SubComp>`, `<Slot>`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct SubtreeCounters {
    shows: usize,
    lists: usize,
    switches: usize,
    slots: usize,
}

struct SubtreeContext<'a> {
    fn_name: &'a str,
    comp_const: Option<&'a str>,
    target: UiTarget,
    uid: String,
    nb_expr: String,
    qb_expr: String,
    sb_expr: String,
    cb_expr: String,
    sh_base_expr: &'a str,
    ls_base_expr: &'a str,
    inst_expr: &'a str,
    dynamic_vars: Vec<(String, String)>,
    focus_scope: FxHashMap<String, ScopeFocusBinding>,
}

struct CompiledSubtree {
    node_count: usize,
    num_count: usize,
    str_count: usize,
    cap_count: usize,
    root_mount_var: String,
    mount_lines: Vec<String>,
    patch_lines: Vec<String>,
}

fn map_prop_const(prop_name: &str, target: UiTarget) -> Option<&'static str> {
    let aliased = match prop_name {
        "bg" | "backgroundColor" => "bgColor",
        "color" => "textColor",
        other => other,
    };
    match target {
        UiTarget::Generic => match aliased {
            "x" | "left" => Some("PROP_X"),
            "y" | "top" => Some("PROP_Y"),
            "right" => Some("PROP_RIGHT"),
            "bottom" => Some("PROP_BOTTOM"),
            "w" | "width" => Some("PROP_W"),
            "h" | "height" => Some("PROP_H"),
            "opacity" => Some("PROP_OPACITY"),
            "scale" => Some("PROP_SCALE"),
            "scaleX" => Some("PROP_SCALE_X"),
            "scaleY" => Some("PROP_SCALE_Y"),
            "translateX" => Some("PROP_TRANSLATE_X"),
            "translateY" => Some("PROP_TRANSLATE_Y"),
            "rotation" | "rotate" => Some("PROP_ROTATION"),
            "originX" => Some("PROP_ORIGIN_X"),
            "originY" => Some("PROP_ORIGIN_Y"),
            "bgColor" => Some("PROP_BG_COLOR"),
            "fgColor" | "textColor" => Some("PROP_FG_COLOR"),
            "borderColor" => Some("PROP_BORDER_COLOR"),
            "borderWidth" => Some("PROP_BORDER_WIDTH"),
            "borderRadius" | "radius" => Some("PROP_BORDER_RADIUS"),
            "fontSlot" => Some("PROP_FONT_SLOT"),
            "textAlign" => Some("PROP_TEXT_ALIGN"),
            "overflow" => Some("PROP_OVERFLOW"),
            "contain" => Some("PROP_CONTAIN"),
            "display" => Some("PROP_DISPLAY"),
            "hitPass" => Some("PROP_HIT_PASS"),
            "visible" => Some("PROP_VISIBLE"),
            "zIndex" => Some("PROP_Z_INDEX"),
            "value" => Some("PROP_VALUE"),
            _ => None,
        },
        UiTarget::Pocket => match aliased {
            "x" | "left" => Some("POCKET_PROP_INSET_L"),
            "y" | "top" => Some("POCKET_PROP_INSET_T"),
            "right" => Some("POCKET_PROP_INSET_R"),
            "bottom" => Some("POCKET_PROP_INSET_B"),
            "w" | "width" => Some("POCKET_PROP_WIDTH"),
            "h" | "height" => Some("POCKET_PROP_HEIGHT"),
            "opacity" => Some("POCKET_PROP_OPACITY"),
            "scale" => Some("POCKET_PROP_SCALE"),
            "scaleX" => Some("POCKET_PROP_SCALE_X"),
            "scaleY" => Some("POCKET_PROP_SCALE_Y"),
            "translateX" => Some("POCKET_PROP_TRANSLATE_X"),
            "translateY" => Some("POCKET_PROP_TRANSLATE_Y"),
            "rotation" | "rotate" => Some("POCKET_PROP_ROTATE"),
            "originX" => Some("POCKET_PROP_ORIGIN_X"),
            "originY" => Some("POCKET_PROP_ORIGIN_Y"),
            "bgColor" => Some("POCKET_PROP_BG_COLOR"),
            "fgColor" | "textColor" => Some("POCKET_PROP_TEXT_COLOR"),
            "borderColor" => Some("POCKET_PROP_BORDER_COLOR"),
            "borderWidth" => Some("POCKET_PROP_BORDER_WIDTH"),
            "borderRadius" | "radius" => Some("POCKET_PROP_RADIUS"),
            "fontSlot" => Some("POCKET_PROP_FONT_SLOT"),
            "textAlign" => Some("POCKET_PROP_TEXT_ALIGN"),
            "overflow" => Some("POCKET_PROP_OVERFLOW"),
            "contain" => Some("POCKET_PROP_CONTAIN"),
            "display" => Some("POCKET_PROP_DISPLAY"),
            "hitPass" => Some("POCKET_PROP_HIT_PASS"),
            "zIndex" => Some("POCKET_PROP_Z_INDEX"),
            _ => None,
        },
    }
}

fn is_color_prop(prop_name: &str) -> bool {
    matches!(
        prop_name,
        "bg" | "backgroundColor" | "bgColor" | "color" | "fgColor" | "textColor" | "borderColor"
    )
}

fn gesture_meta(attr_name: &str) -> Option<(usize, usize, &'static str)> {
    // Returns `(gesture_kind_id, expected_ev_arity, fallback_binder_fn)`
    match attr_name {
        "onLongPress" => Some((0, 0, "bindNodeLongPress")),
        "onSwipe" => Some((1, 2, "bindNodeSwipe")),
        "onPan" => Some((2, 1, "bindNodePan")),
        "onPanStart" => Some((3, 1, "bindNodePanStart")),
        "onPanMove" => Some((4, 1, "bindNodePanMove")),
        "onPanEnd" => Some((5, 1, "bindNodePanEnd")),
        _ => None,
    }
}

fn compile_subtree(
    root_el: &JsxElement,
    ctx_cfg: &SubtreeContext<'_>,
    style_table: &mut StyleTable,
    comp_registry: &FxHashMap<String, ComponentParamAnalysis>,
    elm: &mut ElmRegistry,
    counters: &mut SubtreeCounters,
    extra_decls: &mut Vec<String>,
) -> Result<CompiledSubtree, String> {
    let mut node_count = 0usize;
    let mut num_count = 0usize;
    let mut str_count = 0usize;
    let mut cap_count = 0usize;
    let mut comp_call_count = 0usize;
    let mut mount_lines = Vec::new();
    let mut patch_lines = Vec::new();
    let mut loaded_nodes: FxHashMap<usize, String> = FxHashMap::default();

    let dyn_names: Vec<String> = ctx_cfg
        .dynamic_vars
        .iter()
        .map(|(n, _)| n.clone())
        .collect();
    let dyn_refs: Vec<(&str, &str)> = ctx_cfg
        .dynamic_vars
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();

    let mut ensure_node_var = |slot_idx: usize, patch_lines: &mut Vec<String>| -> String {
        if let Some(v) = loaded_nodes.get(&slot_idx) {
            return v.clone();
        }
        let v = format!("__n_{}_{slot_idx}", ctx_cfg.uid);
        patch_lines.push(format!(
            "  const {v} = slotNode(ctx, {} + {slot_idx});",
            ctx_cfg.nb_expr
        ));
        loaded_nodes.insert(slot_idx, v.clone());
        v
    };

    struct VisitEnv<'a, 'b> {
        ctx_cfg: &'a SubtreeContext<'a>,
        style_table: &'b mut StyleTable,
        comp_registry: &'b FxHashMap<String, ComponentParamAnalysis>,
        elm: &'b mut ElmRegistry,
        counters: &'b mut SubtreeCounters,
        extra_decls: &'b mut Vec<String>,
        dyn_names: &'a [String],
        dyn_refs: &'a [(&'a str, &'a str)],
        node_count: &'b mut usize,
        num_count: &'b mut usize,
        str_count: &'b mut usize,
        cap_count: &'b mut usize,
        comp_call_count: &'b mut usize,
        mount_lines: &'b mut Vec<String>,
        patch_lines: &'b mut Vec<String>,
    }

    fn is_dyn_expr(is_static_lit: bool, code: &str, dyn_names: &[String]) -> bool {
        !is_static_lit || expr_references_any(code, dyn_names)
    }

    fn emit_prop_write(
        env: &mut VisitEnv<'_, '_>,
        ensure_node_var: &mut dyn FnMut(usize, &mut Vec<String>) -> String,
        my_slot: usize,
        mount_var: &str,
        prop_name: &str,
        raw_expr: &str,
    ) -> Result<Option<String>, String> {
        let mut val_code = erase_inline_focus_calls(raw_expr)?;
        if is_color_prop(prop_name) {
            val_code = replace_hex_color_literals(&val_code);
        }
        let is_stat = classify_expr_static(&val_code);
        let dyn_flag = is_dyn_expr(is_stat, &val_code, env.dyn_names);

        if prop_name == "visible" && env.ctx_cfg.target == UiTarget::Pocket {
            let disp_val = format!("(({val_code}) ? 0 : 1)");
            if !dyn_flag {
                return Ok(Some(format!(
                    "  setStaticProp(ctx, {mount_var}, POCKET_PROP_DISPLAY, {disp_val});"
                )));
            }
            let n_var = ensure_node_var(my_slot, env.patch_lines);
            let q_idx = *env.num_count;
            *env.num_count += 1;
            env.patch_lines.push(format!(
                "  patchProp(ctx, {} + {q_idx}, {n_var}, POCKET_PROP_DISPLAY, {disp_val});",
                env.ctx_cfg.qb_expr
            ));
            return Ok(None);
        }

        let prop_const = map_prop_const(prop_name, env.ctx_cfg.target).ok_or_else(|| {
            format!(
                "unsupported style/JSX property `{prop_name}` in {}",
                env.ctx_cfg.fn_name
            )
        })?;
        if !dyn_flag {
            return Ok(Some(format!(
                "  setStaticProp(ctx, {mount_var}, {prop_const}, {val_code});"
            )));
        }
        let n_var = ensure_node_var(my_slot, env.patch_lines);
        let q_idx = *env.num_count;
        *env.num_count += 1;
        env.patch_lines.push(format!(
            "  patchProp(ctx, {} + {q_idx}, {n_var}, {prop_const}, {val_code});",
            env.ctx_cfg.qb_expr
        ));
        Ok(None)
    }

    struct ShowBranchCompiled {
        show_helper: String,
        sub_sh_id_expr: String,
        sub_nb_var: String,
        sub_qb_var: String,
        sub_sb_var: String,
        sub: CompiledSubtree,
        fb_helper: Option<String>,
        fb_nb_var: String,
        fb_qb_var: String,
        fb_sb_var: String,
        fb_sub: Option<CompiledSubtree>,
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_show_branch(
        env: &mut VisitEnv<'_, '_>,
        primary_el: &JsxElement,
        fallback_el: Option<&JsxElement>,
        parent_var: &str,
        anchor_expr: &str,
        keep_alive_code: &str,
    ) -> Result<ShowBranchCompiled, String> {
        let show_idx = env.counters.shows;
        env.counters.shows += 1;
        let show_helper = format!(
            "__mount_show_{}_{}_{show_idx}",
            env.ctx_cfg.fn_name, env.ctx_cfg.uid
        );
        let sub_uid = format!("{}_sh{show_idx}", env.ctx_cfg.uid);
        let sub_sh_id_expr = format!("{} + {show_idx}", env.ctx_cfg.sh_base_expr);
        let sub_nb_var = format!("__snb_{}_{show_idx}", env.ctx_cfg.uid);
        let sub_qb_var = format!("__sqb_{}_{show_idx}", env.ctx_cfg.uid);
        let sub_sb_var = format!("__ssb_{}_{show_idx}", env.ctx_cfg.uid);

        // Allocate non-overlapping CaptureBank offset for this branch so sibling
        // branches & parent handlers never clobber `__cb + 0`!
        let branch_cap_offset = *env.cap_count;
        let branch_cb_expr = if branch_cap_offset == 0 {
            env.ctx_cfg.cb_expr.clone()
        } else {
            format!("({} + {branch_cap_offset})", env.ctx_cfg.cb_expr)
        };

        let saved_counters = SubtreeCounters {
            shows: env.counters.shows,
            lists: env.counters.lists,
            switches: env.counters.switches,
            slots: env.counters.slots,
        };
        let mut throwaway_elm = env.elm.clone();

        let patch_sub_ctx = SubtreeContext {
            fn_name: env.ctx_cfg.fn_name,
            comp_const: env.ctx_cfg.comp_const,
            target: env.ctx_cfg.target,
            uid: sub_uid.clone(),
            nb_expr: sub_nb_var.clone(),
            qb_expr: sub_qb_var.clone(),
            sb_expr: sub_sb_var.clone(),
            cb_expr: branch_cb_expr,
            sh_base_expr: env.ctx_cfg.sh_base_expr,
            ls_base_expr: env.ctx_cfg.ls_base_expr,
            inst_expr: env.ctx_cfg.inst_expr,
            dynamic_vars: env.ctx_cfg.dynamic_vars.clone(),
            focus_scope: env.ctx_cfg.focus_scope.clone(),
        };
        let sub = compile_subtree(
            primary_el,
            &patch_sub_ctx,
            env.style_table,
            env.comp_registry,
            env.elm,
            env.counters,
            env.extra_decls,
        )?;
        *env.cap_count += sub.cap_count;

        // Compile mount helper body using `nb`, `qb`, `sb` parameters and the SAME `uid`
        // so any `__mount_slot_*` helper calls match the declarations emitted in pass 1!
        let mut dummy_counters = saved_counters;
        let mut dummy_decls = Vec::new();
        let mut dummy_styles = StyleTable::new(env.style_table.next_id);
        dummy_styles.map = env.style_table.map.clone();
        dummy_styles.variants = env.style_table.variants.clone();
        let mount_sub_ctx = SubtreeContext {
            uid: sub_uid,
            nb_expr: "nb".to_owned(),
            qb_expr: "qb".to_owned(),
            sb_expr: "sb".to_owned(),
            ..patch_sub_ctx
        };
        let mount_sub = compile_subtree(
            primary_el,
            &mount_sub_ctx,
            &mut dummy_styles,
            env.comp_registry,
            &mut throwaway_elm,
            &mut dummy_counters,
            &mut dummy_decls,
        )?;

        emit_branch_mount_helper(
            &show_helper,
            &mount_sub,
            env.ctx_cfg.comp_const,
            env.extra_decls,
        );

        let fb_nb_var = format!("__sfnb_{}_{show_idx}", env.ctx_cfg.uid);
        let fb_qb_var = format!("__sfqb_{}_{show_idx}", env.ctx_cfg.uid);
        let fb_sb_var = format!("__sfsb_{}_{show_idx}", env.ctx_cfg.uid);
        let mut fb_helper = None;
        let mut fb_sub = None;

        let sub_list_start = saved_counters.lists;
        let sub_list_count = env.counters.lists - sub_list_start;
        let mut fb_list_start = 0usize;
        let mut fb_list_count = 0usize;

        if let Some(fb_el) = fallback_el {
            let fb_h_name = format!(
                "__mount_show_fb_{}_{}_{show_idx}",
                env.ctx_cfg.fn_name, env.ctx_cfg.uid
            );
            let fb_uid = format!("{}_shfb{show_idx}", env.ctx_cfg.uid);
            let fb_cap_offset = *env.cap_count;
            let fb_cb_expr = if fb_cap_offset == 0 {
                env.ctx_cfg.cb_expr.clone()
            } else {
                format!("({} + {fb_cap_offset})", env.ctx_cfg.cb_expr)
            };
            let saved_fb_counters = SubtreeCounters {
                shows: env.counters.shows,
                lists: env.counters.lists,
                switches: env.counters.switches,
                slots: env.counters.slots,
            };
            let mut fb_dummy_elm = env.elm.clone();
            let patch_fb_ctx = SubtreeContext {
                fn_name: env.ctx_cfg.fn_name,
                comp_const: env.ctx_cfg.comp_const,
                target: env.ctx_cfg.target,
                uid: fb_uid.clone(),
                nb_expr: fb_nb_var.clone(),
                qb_expr: fb_qb_var.clone(),
                sb_expr: fb_sb_var.clone(),
                cb_expr: fb_cb_expr,
                sh_base_expr: env.ctx_cfg.sh_base_expr,
                ls_base_expr: env.ctx_cfg.ls_base_expr,
                inst_expr: env.ctx_cfg.inst_expr,
                dynamic_vars: env.ctx_cfg.dynamic_vars.clone(),
                focus_scope: env.ctx_cfg.focus_scope.clone(),
            };
            let fb_compiled = compile_subtree(
                fb_el,
                &patch_fb_ctx,
                env.style_table,
                env.comp_registry,
                env.elm,
                env.counters,
                env.extra_decls,
            )?;
            *env.cap_count += fb_compiled.cap_count;
            fb_list_start = saved_fb_counters.lists;
            fb_list_count = env.counters.lists - fb_list_start;

            let mut fb_dummy_c = saved_fb_counters;
            let mut fb_dummy_d = Vec::new();
            let mut fb_dummy_s = StyleTable::new(env.style_table.next_id);
            fb_dummy_s.map = env.style_table.map.clone();
            fb_dummy_s.variants = env.style_table.variants.clone();
            let mount_fb_ctx = SubtreeContext {
                uid: fb_uid,
                nb_expr: "nb".to_owned(),
                qb_expr: "qb".to_owned(),
                sb_expr: "sb".to_owned(),
                ..patch_fb_ctx
            };
            let mount_fb = compile_subtree(
                fb_el,
                &mount_fb_ctx,
                &mut fb_dummy_s,
                env.comp_registry,
                &mut fb_dummy_elm,
                &mut fb_dummy_c,
                &mut fb_dummy_d,
            )?;
            emit_branch_mount_helper(
                &fb_h_name,
                &mount_fb,
                env.ctx_cfg.comp_const,
                env.extra_decls,
            );
            fb_helper = Some(fb_h_name);
            fb_sub = Some(fb_compiled);
        }

        let (f_nc, f_qc, f_sc, f_cc) = fb_sub
            .as_ref()
            .map(|f| (f.node_count, f.num_count, f.str_count, f.cap_count))
            .unwrap_or((0, 0, 0, 0));
        let has_nested_shows = env.counters.shows > saved_counters.shows;
        let has_nested_lists = sub_list_count > 0 || fb_list_count > 0;
        let has_nested_caps = sub.cap_count > 0 || f_cc > 0;
        let sh_arg = if has_nested_shows {
            env.ctx_cfg.sh_base_expr
        } else {
            "-1"
        };
        let ls_arg = if has_nested_lists {
            env.ctx_cfg.ls_base_expr
        } else {
            "-1"
        };
        let cb_arg = if has_nested_caps {
            env.ctx_cfg.cb_expr.as_str()
        } else {
            "-1"
        };

        if env.ctx_cfg.comp_const.is_some() {
            env.mount_lines.push(format!(
                "  ensureShowRegionAt(ctx, {sub_sh_id_expr}, {parent_var}, {anchor_expr}, {}, {}, {}, {keep_alive_code}, __inst, {f_nc}, {f_qc}, {f_sc}, {sh_arg}, {ls_arg}, {cb_arg}, {sub_list_start}, {sub_list_count}, {fb_list_start}, {fb_list_count});",
                sub.node_count,
                sub.num_count,
                sub.str_count,
            ));
        } else {
            env.mount_lines.push(format!(
                "  createShowRegion(ctx, {parent_var}, {anchor_expr}, {}, {}, {}, {keep_alive_code}, {f_nc}, {f_qc}, {f_sc});",
                sub.node_count, sub.num_count, sub.str_count
            ));
        }

        Ok(ShowBranchCompiled {
            show_helper,
            sub_sh_id_expr,
            sub_nb_var,
            sub_qb_var,
            sub_sb_var,
            sub,
            fb_helper,
            fb_nb_var,
            fb_qb_var,
            fb_sb_var,
            fb_sub,
        })
    }

    fn emit_branch_mount_helper(
        helper_name: &str,
        mount_sub: &CompiledSubtree,
        comp_const: Option<&str>,
        extra_decls: &mut Vec<String>,
    ) {
        let mut prologue = Vec::new();
        if let Some(cc) = comp_const {
            if mount_sub.mount_lines.iter().any(|l| l.contains("__shBase")) {
                prologue.push(format!(
                    "  const __shBase = __shBaseArg >= 0 ? __shBaseArg : (__inst >= 0 ? instShowBase(ctx, __inst) : instShowBase(ctx, rootCompInstance(ctx, {cc})));"
                ));
            }
            if mount_sub.mount_lines.iter().any(|l| l.contains("__lsBase")) {
                prologue.push(format!(
                    "  const __lsBase = __lsBaseArg >= 0 ? __lsBaseArg : (__inst >= 0 ? instListBase(ctx, __inst) : instListBase(ctx, rootCompInstance(ctx, {cc})));"
                ));
            }
            if mount_sub.mount_lines.iter().any(|l| l.contains("__cb")) {
                prologue.push(format!(
                    "  const __cb = __cbArg >= 0 ? __cbArg : (__inst >= 0 ? instCapBase(ctx, __inst) : instCapBase(ctx, rootCompInstance(ctx, {cc})));"
                ));
            }
        }
        let mut lines = vec![format!(
            "function {helper_name}(ctx: number, parentId: number, anchorId: number, nb: number, qb: number, sb: number, __inst: number = -1, __shBaseArg: number = -1, __lsBaseArg: number = -1, __cbArg: number = -1): number {{"
        )];
        lines.extend(prologue);
        lines.extend(mount_sub.mount_lines.iter().cloned());
        lines.push(format!("  return {};", mount_sub.root_mount_var));
        lines.push("}".to_owned());
        extra_decls.push(lines.join("\n"));
    }

    fn emit_show_patch_lines(
        sub: &CompiledSubtree,
        sh_id_expr: &str,
        nb_var: &str,
        qb_var: &str,
        sb_var: &str,
        is_fallback: bool,
        indent: &str,
    ) -> Vec<String> {
        let mut out = Vec::new();
        if sub.patch_lines.is_empty() {
            return out;
        }
        let (nb_fn, qb_fn, sb_fn) = if is_fallback {
            (
                "showFallbackNodeBase",
                "showFallbackNumBase",
                "showFallbackStrBase",
            )
        } else {
            ("showNodeBase", "showNumBase", "showStrBase")
        };
        if sub.node_count > 0 {
            out.push(format!(
                "{indent}const {nb_var} = {nb_fn}(ctx, {sh_id_expr});"
            ));
        }
        if sub.num_count > 0 {
            out.push(format!(
                "{indent}const {qb_var} = {qb_fn}(ctx, {sh_id_expr});"
            ));
        }
        if sub.str_count > 0 {
            out.push(format!(
                "{indent}const {sb_var} = {sb_fn}(ctx, {sh_id_expr});"
            ));
        }
        for pl in &sub.patch_lines {
            out.push(format!("{indent}{}", pl.trim_start()));
        }
        out
    }

    fn compile_list_element(
        env: &mut VisitEnv<'_, '_>,
        el: &JsxElement,
        parent_var: &str,
        anchor_expr: &str,
        is_indexed: bool,
    ) -> Result<(), String> {
        let each_attr = el.attrs.iter().find(|a| a.name == "each").ok_or_else(|| {
            format!(
                "<{}> in {} requires `each={{...}}`",
                el.tag, env.ctx_cfg.fn_name
            )
        })?;
        let key_attr = if is_indexed {
            None
        } else {
            Some(el.attrs.iter().find(|a| a.name == "key").ok_or_else(|| {
                format!("<For> in {} requires `key={{...}}`", env.ctx_cfg.fn_name)
            })?)
        };
        let cb_raw = el.render_callback.as_deref().ok_or_else(|| {
            format!(
                "<{}> in {} requires `{{(item, idx) => <.../>}}`",
                el.tag, env.ctx_cfg.fn_name
            )
        })?;
        let max_rows_code = el
            .attrs
            .iter()
            .find(|a| a.name == "maxRows")
            .map(|a| a.code.as_str())
            .unwrap_or("16");
        let pool_code = el
            .attrs
            .iter()
            .find(|a| a.name == "poolNodes")
            .map(|a| a.code.as_str())
            .unwrap_or("true");

        let list_idx = env.counters.lists;
        env.counters.lists += 1;
        let key_helper = format!(
            "__key_for_{}_{}_{list_idx}",
            env.ctx_cfg.fn_name, env.ctx_cfg.uid
        );
        let mount_helper = format!(
            "__mount_for_{}_{}_{list_idx}",
            env.ctx_cfg.fn_name, env.ctx_cfg.uid
        );
        let patch_helper = format!(
            "__patch_for_{}_{}_{list_idx}",
            env.ctx_cfg.fn_name, env.ctx_cfg.uid
        );
        let list_id_expr = format!("{} + {list_idx}", env.ctx_cfg.ls_base_expr);

        let mut key_fn_ref = String::new();
        if let Some(ka) = key_attr {
            let trimmed = ka.code.trim();
            if is_valid_ident(trimmed) {
                key_fn_ref = trimmed.to_owned();
            } else {
                let parsed_key =
                    super::elm::parse_arrow_or_fn_recipe(trimmed, env.ctx_cfg.fn_name)?;
                let kp = parsed_key.params.first().ok_or_else(|| {
                    format!("invalid key arrow in <For> in {}", env.ctx_cfg.fn_name)
                })?;
                let kp_decl = kp.raw.clone();
                let mut k_body = erase_inline_focus_calls(&parsed_key.body)?;
                if !k_body.trim_start().starts_with('{') {
                    k_body = format!("{{ return {k_body}; }}");
                }
                if expr_references_any(&k_body, env.dyn_names) {
                    env.patch_lines.push(format!(
                        "  const {key_helper} = ({kp_decl}): number => {k_body};"
                    ));
                } else {
                    env.extra_decls
                        .push(format!("function {key_helper}({kp_decl}): number {k_body}"));
                }
                key_fn_ref = key_helper;
            }
        }

        let (item_param_raw, index_param_raw, cb_body) =
            parse_list_callback(cb_raw, env.ctx_cfg.fn_name, &el.tag)?;
        let (prefix_body, suffix_body, row_root) = extract_return_or_root_jsx(&cb_body)?;

        let row_param_specs =
            parse_param_spec_list(&format!("{item_param_raw}, {index_param_raw}"))?;
        let item_spec = &row_param_specs[0];
        let index_spec = &row_param_specs[1];

        // Resolve whether `each` is `$focus(base.arrField)` or `base.arrField` on a focused struct!
        let (each_value_expr, row_focus_binding, inferred_elem_ty) = resolve_list_each_focus(
            &each_attr.code,
            &index_spec.name,
            &env.ctx_cfg.focus_scope,
            env.elm,
        )?;

        let mut row_focus_scope = env.ctx_cfg.focus_scope.clone();
        if let Some(rfb) = row_focus_binding {
            row_focus_scope.insert(item_spec.name.clone(), rfb);
        }

        let mut row_dyn_vars = env.ctx_cfg.dynamic_vars.clone();
        let item_ty = item_spec
            .type_ann
            .as_deref()
            .map(|t| unwrap_focus_or_draft_type(t).unwrap_or(t).to_owned())
            .or(inferred_elem_ty)
            .unwrap_or_else(|| "unknown".to_owned());
        for bn in &item_spec.bound_names {
            row_dyn_vars.push((bn.clone(), item_ty.clone()));
        }
        for bn in &index_spec.bound_names {
            row_dyn_vars.push((bn.clone(), "number".to_owned()));
        }
        for loc in extract_local_names(&prefix_body) {
            row_dyn_vars.push((loc, "unknown".to_owned()));
        }

        let row_ctx = SubtreeContext {
            fn_name: env.ctx_cfg.fn_name,
            comp_const: env.ctx_cfg.comp_const,
            target: env.ctx_cfg.target,
            uid: format!("{}_ls{list_idx}", env.ctx_cfg.uid),
            nb_expr: "nb".to_owned(),
            qb_expr: "qb".to_owned(),
            sb_expr: "sb".to_owned(),
            cb_expr: "cb".to_owned(),
            sh_base_expr: "__shBase",
            ls_base_expr: "__lsBase",
            inst_expr: "__inst",
            dynamic_vars: row_dyn_vars.clone(),
            focus_scope: row_focus_scope.clone(),
        };

        // Give each row its own isolated show/list region counter space so rows
        // containing `<Show>`, `<Switch>`, or nested `<For>` never collide!
        let mut row_counters = SubtreeCounters {
            shows: 0,
            lists: 0,
            switches: 0,
            slots: 0,
        };
        let row_compiled = compile_subtree(
            &row_root,
            &row_ctx,
            env.style_table,
            env.comp_registry,
            env.elm,
            &mut row_counters,
            env.extra_decls,
        )?;

        env.extra_decls.push(format!(
            "function {mount_helper}(ctx: number, parentId: number, anchorId: number, nb: number, qb: number, sb: number, cb: number, __shBase: number = 0, __lsBase: number = 0, __inst: number = -1): number {{\n  void cb; void __shBase; void __lsBase; void __inst;\n{}\n  return {};\n}}",
            row_compiled.mount_lines.join("\n"),
            row_compiled.root_mount_var
        ));

        let row_dyn_refs: Vec<(&str, &str)> = row_dyn_vars
            .iter()
            .map(|(n, t)| (n.as_str(), t.as_str()))
            .collect();
        let clean_prefix = rewrite_tx_and_focus_exprs(
            &prefix_body,
            env.ctx_cfg.fn_name,
            env.ctx_cfg.inst_expr,
            &row_dyn_refs,
            &row_focus_scope,
            env.elm,
            env.extra_decls,
        )?;
        let clean_suffix = rewrite_tx_and_focus_exprs(
            &suffix_body,
            env.ctx_cfg.fn_name,
            env.ctx_cfg.inst_expr,
            &row_dyn_refs,
            &row_focus_scope,
            env.elm,
            env.extra_decls,
        )?;

        let combined_row_patch = format!(
            "{clean_prefix}\n{}\n{clean_suffix}",
            row_compiled.patch_lines.join("\n")
        );
        let mut shadowed: Vec<&str> = Vec::new();
        for bn in &item_spec.bound_names {
            shadowed.push(bn.as_str());
        }
        for bn in &index_spec.bound_names {
            shadowed.push(bn.as_str());
        }
        let unshadowed_outer: Vec<String> = env
            .dyn_names
            .iter()
            .filter(|d| !shadowed.contains(&d.as_str()))
            .cloned()
            .collect();

        let item_param_typed = if item_spec.type_ann.is_some() {
            replace_focus_types_in_fn_header(&item_param_raw)
        } else {
            format!("{}: {item_ty}", item_spec.raw)
        };
        let index_param_typed = if index_spec.type_ann.is_some() {
            index_param_raw.clone()
        } else {
            format!("{}: number", index_spec.raw)
        };

        if expr_references_any(&combined_row_patch, &unshadowed_outer) {
            let mut lines = vec![format!(
                "  const {patch_helper} = ({item_param_typed}, ctx: number, nb: number, qb: number, sb: number, {index_param_typed}, cb: number, __shBase: number = 0, __lsBase: number = 0, __inst: number = -1): void => {{ void cb; void __shBase; void __lsBase; void __inst; {clean_prefix}"
            )];
            for pl in &row_compiled.patch_lines {
                lines.push(format!("  {pl}"));
            }
            lines.push(format!("  {clean_suffix}}};"));
            env.patch_lines.extend(lines);
        } else {
            let mut lines = vec![format!(
                "function {patch_helper}({item_param_typed}, ctx: number, nb: number, qb: number, sb: number, {index_param_typed}, cb: number, __shBase: number = 0, __lsBase: number = 0, __inst: number = -1): void {{ void cb; void __shBase; void __lsBase; void __inst; {clean_prefix}"
            )];
            lines.extend(row_compiled.patch_lines.iter().cloned());
            lines.push(format!("{clean_suffix}}}"));
            env.extra_decls.push(lines.join("\n"));
        }

        if env.ctx_cfg.comp_const.is_some() {
            env.mount_lines.push(format!(
                "  ensureKeyedListRegionAt(ctx, {list_id_expr}, {parent_var}, {anchor_expr}, {max_rows_code}, {}, {}, {}, {pool_code}, {}, {}, {}, {});",
                row_compiled.node_count,
                row_compiled.num_count,
                row_compiled.str_count,
                row_compiled.cap_count,
                row_counters.shows,
                row_counters.lists,
                env.ctx_cfg.inst_expr
            ));
        } else {
            env.mount_lines.push(format!(
                "  createKeyedListRegion(ctx, {parent_var}, {anchor_expr}, {max_rows_code}, {}, {}, {}, {pool_code}, {}, {}, {}, {});",
                row_compiled.node_count,
                row_compiled.num_count,
                row_compiled.str_count,
                row_compiled.cap_count,
                row_counters.shows,
                row_counters.lists,
                env.ctx_cfg.inst_expr
            ));
        }

        if is_indexed {
            env.patch_lines.push(format!(
                "  reconcileIndexedList(ctx, {list_id_expr}, {each_value_expr}, {mount_helper}, {patch_helper});"
            ));
        } else {
            env.patch_lines.push(format!(
                "  reconcileKeyedList(ctx, {list_id_expr}, {each_value_expr}, {key_fn_ref}, {mount_helper}, {patch_helper});"
            ));
        }
        Ok(())
    }

    fn visit(
        env: &mut VisitEnv<'_, '_>,
        ensure_node_var: &mut dyn FnMut(usize, &mut Vec<String>) -> String,
        el: &JsxElement,
        parent_var: &str,
        anchor_expr: &str,
    ) -> Result<String, String> {
        // Fragment `<>...</>`
        if el.tag.is_empty() {
            let mut first_root = "0".to_owned();
            for ch in &el.children {
                if let JsxNode::Element(cel) = ch {
                    let v = visit(env, ensure_node_var, cel, parent_var, anchor_expr)?;
                    if first_root == "0" {
                        first_root = v;
                    }
                }
            }
            return Ok(first_root);
        }

        // `<Slot />` (`children` zero-VNode region)
        if el.tag == "Slot" {
            let slot_idx = env.counters.slots;
            env.counters.slots += 1;
            let mount_var = format!("__mslot_{}_{slot_idx}", env.ctx_cfg.uid);
            env.mount_lines.push(format!(
                "  const {mount_var} = mountInstSlot(ctx, __inst, {slot_idx}, {parent_var}, {anchor_expr});"
            ));
            env.patch_lines
                .push(format!("  patchInstSlot(ctx, __inst, {slot_idx});"));
            return Ok(mount_var);
        }

        // `<Show when={...} [fallback={...}] [keepAlive={...}]>`
        if el.tag == "Show" {
            let when_attr = el.attrs.iter().find(|a| a.name == "when").ok_or_else(|| {
                format!("<Show> requires `when={{...}}` in {}", env.ctx_cfg.fn_name)
            })?;
            let keep_code = el
                .attrs
                .iter()
                .find(|a| a.name == "keepAlive")
                .map(|a| a.code.as_str())
                .unwrap_or("false");
            let elem_children: Vec<&JsxElement> = el
                .children
                .iter()
                .filter_map(|c| match c {
                    JsxNode::Element(ce) => Some(ce),
                    JsxNode::TextExpr { .. } => None,
                })
                .collect();
            if elem_children.len() != 1 {
                return Err(format!(
                    "<Show> in {} must have exactly 1 root child element",
                    env.ctx_cfg.fn_name
                ));
            }
            let fb_el = el
                .attrs
                .iter()
                .find(|a| a.name == "fallback")
                .and_then(|a| a.jsx_element.as_deref())
                .and_then(|n| match n {
                    JsxNode::Element(fe) => Some(fe),
                    JsxNode::TextExpr { .. } => None,
                });

            let branch = compile_show_branch(
                env,
                elem_children[0],
                fb_el,
                parent_var,
                anchor_expr,
                keep_code,
            )?;
            let when_clean = erase_inline_focus_calls(&when_attr.code)?;
            if let (Some(fb_h), Some(fb_sub)) = (&branch.fb_helper, &branch.fb_sub) {
                let br_var = format!("__shb_{}", branch.sub_nb_var);
                env.patch_lines.push(format!(
                    "  const {br_var} = syncShowRegion(ctx, {}, {when_clean}, {}, {fb_h});",
                    branch.sub_sh_id_expr, branch.show_helper
                ));
                env.patch_lines.push(format!("  if ({br_var} === 1) {{"));
                env.patch_lines.extend(emit_show_patch_lines(
                    &branch.sub,
                    &branch.sub_sh_id_expr,
                    &branch.sub_nb_var,
                    &branch.sub_qb_var,
                    &branch.sub_sb_var,
                    false,
                    "    ",
                ));
                env.patch_lines
                    .push(format!("  }} else if ({br_var} === 2) {{"));
                env.patch_lines.extend(emit_show_patch_lines(
                    fb_sub,
                    &branch.sub_sh_id_expr,
                    &branch.fb_nb_var,
                    &branch.fb_qb_var,
                    &branch.fb_sb_var,
                    true,
                    "    ",
                ));
                env.patch_lines.push("  }".to_owned());
            } else {
                env.patch_lines.push(format!(
                    "  if (syncShowRegion(ctx, {}, {when_clean}, {}) === 1) {{",
                    branch.sub_sh_id_expr, branch.show_helper
                ));
                env.patch_lines.extend(emit_show_patch_lines(
                    &branch.sub,
                    &branch.sub_sh_id_expr,
                    &branch.sub_nb_var,
                    &branch.sub_qb_var,
                    &branch.sub_sb_var,
                    false,
                    "    ",
                ));
                env.patch_lines.push("  }".to_owned());
            }
            return Ok("0".to_owned());
        }

        // `<Switch>` + `<Match>`
        if el.tag == "Switch" {
            let default_keep = el
                .attrs
                .iter()
                .find(|a| a.name == "keepAlive")
                .map(|a| a.code.as_str())
                .unwrap_or("false");
            let match_els: Vec<&JsxElement> = el
                .children
                .iter()
                .filter_map(|c| match c {
                    JsxNode::Element(ce) => Some(ce),
                    JsxNode::TextExpr { .. } => None,
                })
                .collect();
            if match_els.is_empty() {
                return Err(format!(
                    "<Switch> in {} must contain at least one <Match>",
                    env.ctx_cfg.fn_name
                ));
            }
            let sw_idx = env.counters.switches;
            env.counters.switches += 1;
            let sw_var = format!("__sw_{}_{sw_idx}", env.ctx_cfg.uid);
            let mut branches = Vec::with_capacity(match_els.len());

            for m_el in match_els {
                if m_el.tag != "Match" {
                    return Err(format!(
                        "<Switch> in {} only accepts <Match> children, got <{}>",
                        env.ctx_cfg.fn_name, m_el.tag
                    ));
                }
                let m_children: Vec<&JsxElement> = m_el
                    .children
                    .iter()
                    .filter_map(|c| match c {
                        JsxNode::Element(ce) => Some(ce),
                        JsxNode::TextExpr { .. } => None,
                    })
                    .collect();
                if m_children.len() != 1 {
                    return Err(format!(
                        "<Match> in {} must have exactly 1 root child element",
                        env.ctx_cfg.fn_name
                    ));
                }
                let when_code = m_el
                    .attrs
                    .iter()
                    .find(|a| a.name == "when")
                    .map(|a| erase_inline_focus_calls(&a.code))
                    .transpose()?
                    .unwrap_or_else(|| "true".to_owned());
                let keep_code = m_el
                    .attrs
                    .iter()
                    .find(|a| a.name == "keepAlive")
                    .map(|a| a.code.as_str())
                    .unwrap_or(default_keep);
                let compiled_b = compile_show_branch(
                    env,
                    m_children[0],
                    None,
                    parent_var,
                    anchor_expr,
                    keep_code,
                )?;
                branches.push((when_code, compiled_b));
            }

            env.patch_lines
                .push(format!("  let {sw_var}: number = -1;"));
            for (i, (w_code, _)) in branches.iter().enumerate() {
                let kw = if i == 0 { "if" } else { "else if" };
                env.patch_lines
                    .push(format!("  {kw} ({w_code}) {{ {sw_var} = {i}; }}"));
            }
            for (i, (_, b)) in branches.iter().enumerate() {
                env.patch_lines.push(format!(
                    "  if ({sw_var} !== {i}) {{ hideShowRegion(ctx, {}); }}",
                    b.sub_sh_id_expr
                ));
            }
            for (i, (_, b)) in branches.iter().enumerate() {
                let kw = if i == 0 { "if" } else { "else if" };
                env.patch_lines
                    .push(format!("  {kw} ({sw_var} === {i}) {{"));
                env.patch_lines.push(format!(
                    "    if (syncShowRegion(ctx, {}, true, {}) === 1) {{",
                    b.sub_sh_id_expr, b.show_helper
                ));
                env.patch_lines.extend(emit_show_patch_lines(
                    &b.sub,
                    &b.sub_sh_id_expr,
                    &b.sub_nb_var,
                    &b.sub_qb_var,
                    &b.sub_sb_var,
                    false,
                    "      ",
                ));
                env.patch_lines.push("    }".to_owned());
                env.patch_lines.push("  }".to_owned());
            }
            return Ok("0".to_owned());
        }

        if el.tag == "For" {
            compile_list_element(env, el, parent_var, anchor_expr, false)?;
            return Ok("0".to_owned());
        }
        if el.tag == "Index" {
            compile_list_element(env, el, parent_var, anchor_expr, true)?;
            return Ok("0".to_owned());
        }

        let kind_const = match el.tag.as_str() {
            "View" => Some("NODE_VIEW"),
            "Text" => Some("NODE_TEXT"),
            "Image" => Some("NODE_IMAGE"),
            _ => None,
        };

        // Custom Component `<SubComp ...>{children}</SubComp>`
        if kind_const.is_none() {
            let tb = el.tag.as_bytes();
            if !tb.is_empty() && tb[0].is_ascii_uppercase() && el.tag != "Match" {
                let inst_slot = *env.node_count;
                *env.node_count += 1;
                let c_idx = *env.comp_call_count;
                *env.comp_call_count += 1;
                let mount_var = format!("__mc_{}_{c_idx}", env.ctx_cfg.uid);
                let child_inst_expr = format!("__ci_{}_{c_idx}", env.ctx_cfg.uid);
                env.patch_lines.push(format!(
                    "  const {child_inst_expr}: number = childCompInstance(ctx, {} + {inst_slot});",
                    env.ctx_cfg.nb_expr
                ));

                // If `<SubComp>` was passed JSX children, compile them as a `<Slot />` region descriptor!
                let elem_children: Vec<&JsxElement> = el
                    .children
                    .iter()
                    .filter_map(|c| match c {
                        JsxNode::Element(ce) => Some(ce),
                        JsxNode::TextExpr { .. } => None,
                    })
                    .collect();

                if !elem_children.is_empty() {
                    if let Some(meta) = env.comp_registry.get(&el.tag)
                        && !meta.uses_slot
                    {
                        return Err(format!(
                            "component `<{}>` used in `{}` does not declare `<Slot />` and cannot accept JSX children",
                            el.tag, env.ctx_cfg.fn_name
                        ));
                    }
                    let wrapper_root = if elem_children.len() == 1 {
                        elem_children[0].clone()
                    } else {
                        JsxElement {
                            tag: String::new(),
                            attrs: Vec::new(),
                            children: elem_children
                                .into_iter()
                                .map(|ce| JsxNode::Element(ce.clone()))
                                .collect(),
                            render_callback: None,
                        }
                    };
                    let slot_mount_fn = format!(
                        "__mount_slot_{}_{}_{c_idx}",
                        env.ctx_cfg.fn_name, env.ctx_cfg.uid
                    );
                    let slot_patch_fn = format!(
                        "__patch_slot_{}_{}_{c_idx}",
                        env.ctx_cfg.fn_name, env.ctx_cfg.uid
                    );

                    let slot_base_nb = *env.node_count;
                    let slot_base_qb = *env.num_count;
                    let slot_base_sb = *env.str_count;
                    let slot_base_cb = *env.cap_count;

                    let slot_sub_ctx = SubtreeContext {
                        fn_name: env.ctx_cfg.fn_name,
                        comp_const: env.ctx_cfg.comp_const,
                        target: env.ctx_cfg.target,
                        uid: format!("{}sl{c_idx}", env.ctx_cfg.uid),
                        nb_expr: format!("{} + {slot_base_nb}", env.ctx_cfg.nb_expr),
                        qb_expr: format!("{} + {slot_base_qb}", env.ctx_cfg.qb_expr),
                        sb_expr: format!("{} + {slot_base_sb}", env.ctx_cfg.sb_expr),
                        cb_expr: format!("{} + {slot_base_cb}", env.ctx_cfg.cb_expr),
                        sh_base_expr: env.ctx_cfg.sh_base_expr,
                        ls_base_expr: env.ctx_cfg.ls_base_expr,
                        inst_expr: "__inst",
                        dynamic_vars: env.ctx_cfg.dynamic_vars.clone(),
                        focus_scope: env.ctx_cfg.focus_scope.clone(),
                    };
                    let slot_compiled = compile_subtree(
                        &wrapper_root,
                        &slot_sub_ctx,
                        env.style_table,
                        env.comp_registry,
                        env.elm,
                        env.counters,
                        env.extra_decls,
                    )?;
                    *env.node_count += slot_compiled.node_count;
                    *env.num_count += slot_compiled.num_count;
                    *env.str_count += slot_compiled.str_count;
                    *env.cap_count += slot_compiled.cap_count;

                    // Emit mount & patch functions for the slot.
                    // At root component scope (`uid == "r"`), hoist `slot_mount_fn` as a top-level
                    // zero-closure function loading bases from `__ownerInst`.
                    // Inside nested `<Show>` / `<Switch>` / `<For>` / `<Slot>` regions (`uid != "r"`),
                    // emit `slot_mount_fn` inline inside `env.mount_lines` so it closes over the
                    // region's own `nb`/`qb`/`sb`/`__cb`/`__shBase`/`__lsBase` rather than the
                    // parent component's root instance bases (and avoids duplicate hoisting).
                    let is_root_scope = env.ctx_cfg.uid == "r";
                    if is_root_scope {
                        env.extra_decls.push(format!(
                            "function {slot_mount_fn}(ctx: number, parentId: number, anchorId: number, __ownerInst: number): number {{\n  const __inst = __ownerInst;\n  const nb = instNodeBase(ctx, __ownerInst);\n  const qb = instNumBase(ctx, __ownerInst);\n  const sb = instStrBase(ctx, __ownerInst);\n  const __cb = instCapBase(ctx, __ownerInst);\n  const __shBase = instShowBase(ctx, __ownerInst);\n  const __lsBase = instListBase(ctx, __ownerInst);\n  void __inst; void nb; void qb; void sb; void __cb; void __shBase; void __lsBase;\n{}\n  return {};\n}}",
                            slot_compiled.mount_lines.join("\n"),
                            slot_compiled.root_mount_var
                        ));
                        env.patch_lines.push(format!(
                            "  const {slot_patch_fn} = (ctx: number, __ownerInst: number): void => {{\n    const __inst = __ownerInst;\n    const nb = instNodeBase(ctx, __ownerInst);\n    const qb = instNumBase(ctx, __ownerInst);\n    const sb = instStrBase(ctx, __ownerInst);\n    const __cb = instCapBase(ctx, __ownerInst);\n    const __shBase = instShowBase(ctx, __ownerInst);\n    const __lsBase = instListBase(ctx, __ownerInst);\n    void __inst; void nb; void qb; void sb; void __cb; void __shBase; void __lsBase;\n{}\n  }};",
                            slot_compiled.patch_lines.join("\n")
                        ));
                    } else {
                        env.mount_lines.push(format!(
                            "  const {slot_mount_fn} = (ctx: number, parentId: number, anchorId: number, __ownerInst: number): number => {{\n    const __inst = __ownerInst;\n    void __inst;\n{}\n    return {};\n  }};",
                            slot_compiled.mount_lines.join("\n"),
                            slot_compiled.root_mount_var
                        ));
                        env.patch_lines.push(format!(
                            "  const {slot_patch_fn} = (ctx: number, __ownerInst: number): void => {{\n    const __inst = __ownerInst;\n    void __inst;\n{}\n  }};",
                            slot_compiled.patch_lines.join("\n")
                        ));
                    }
                    // Allocate child instance first or bind slot before mount:
                    // `mount_<SubComp>` calls `mountInstSlot`, so bind in a 2-step pre-alloc OR pass via `mount_<SubComp>`:
                    let pre_inst_var = format!("__ci_{}_{c_idx}", env.ctx_cfg.uid);
                    env.mount_lines.push(format!(
                        "  const {pre_inst_var} = alloc_{}(ctx, {} + {inst_slot}, {});",
                        el.tag, env.ctx_cfg.nb_expr, env.ctx_cfg.inst_expr
                    ));
                    env.mount_lines.push(format!(
                        "  bindInstSlot(ctx, {pre_inst_var}, 0, {slot_mount_fn}, () => {{}}, {});",
                        env.ctx_cfg.inst_expr
                    ));
                    env.mount_lines.push(format!(
                        "  const {mount_var} = mount_{}(ctx, {parent_var}, {anchor_expr}, {} + {inst_slot}, {});",
                        el.tag, env.ctx_cfg.nb_expr, env.ctx_cfg.inst_expr
                    ));
                    let patch_mount_ref = if is_root_scope {
                        slot_mount_fn.as_str()
                    } else {
                        "() => 0"
                    };
                    env.patch_lines.push(format!(
                        "  bindInstSlot(ctx, {child_inst_expr}, 0, {patch_mount_ref}, {slot_patch_fn}, {});",
                        env.ctx_cfg.inst_expr
                    ));
                } else {
                    env.mount_lines.push(format!(
                        "  const {mount_var} = mount_{}(ctx, {parent_var}, {anchor_expr}, {} + {inst_slot}, {});",
                        el.tag, env.ctx_cfg.nb_expr, env.ctx_cfg.inst_expr
                    ));
                }

                let (call_args, focus_meta_stmt) = build_child_component_call(
                    &el.tag,
                    &el.attrs,
                    &child_inst_expr,
                    env.comp_registry,
                    &env.ctx_cfg.focus_scope,
                    env.dyn_refs,
                    env.ctx_cfg.inst_expr,
                    env.elm,
                    env.extra_decls,
                    env.ctx_cfg.fn_name,
                )?;
                if let Some(fstmt) = focus_meta_stmt {
                    env.patch_lines.push(format!("  {fstmt}"));
                }
                env.patch_lines
                    .push(format!("  {}({});", el.tag, call_args.join(", ")));
                return Ok(mount_var);
            }
            return Err(format!(
                "unknown JSX element <{}> in {}",
                el.tag, env.ctx_cfg.fn_name
            ));
        }

        let kind_const = kind_const.unwrap();
        let my_slot = *env.node_count;
        *env.node_count += 1;
        let mount_var = format!("__m_{}_{my_slot}", env.ctx_cfg.uid);
        let mut static_style = "-1".to_owned();
        let mut static_ops: Vec<String> = Vec::new();

        // Merge inline text children `<Text>Count: {n} ms</Text>` if `text={...}` wasn't explicitly set
        let mut merged_attrs = el.attrs.clone();
        if el.tag == "Text" && !merged_attrs.iter().any(|a| a.name == "text") {
            let text_parts: Vec<(bool, &str)> = el
                .children
                .iter()
                .filter_map(|ch| match ch {
                    JsxNode::TextExpr {
                        is_static_lit,
                        code,
                    } => Some((*is_static_lit, code.as_str())),
                    _ => None,
                })
                .collect();
            if text_parts.len() == 1 {
                let raw_c = text_parts[0].1;
                let coerced = if text_parts[0].0
                    || is_single_string_literal(raw_c)
                    || raw_c.trim().starts_with('`')
                {
                    raw_c.to_owned()
                } else {
                    format!("(\"\" + ({raw_c}))")
                };
                merged_attrs.push(JsxAttr {
                    name: "text".to_owned(),
                    is_static_lit: text_parts[0].0,
                    code: coerced,
                    jsx_element: None,
                });
            } else if text_parts.len() > 1 {
                let all_static = text_parts.iter().all(|(st, _)| *st);
                let joined = text_parts
                    .iter()
                    .map(|(_, c)| format!("({c})"))
                    .collect::<Vec<_>>()
                    .join(" + ");
                merged_attrs.push(JsxAttr {
                    name: "text".to_owned(),
                    is_static_lit: all_static,
                    code: format!("(\"\" + {joined})"),
                    jsx_element: None,
                });
            }
        }

        for attr in &merged_attrs {
            let dyn_attr = is_dyn_expr(attr.is_static_lit, &attr.code, env.dyn_names);
            if attr.name == "style" {
                if let Some(entries) = parse_style_object_entries(&attr.code, env.ctx_cfg.fn_name)?
                {
                    for (k, v) in entries {
                        if let Some(sop) =
                            emit_prop_write(env, ensure_node_var, my_slot, &mount_var, &k, &v)?
                        {
                            static_ops.push(sop);
                        }
                    }
                } else {
                    let clean = erase_inline_focus_calls(&attr.code)?;
                    if !dyn_attr {
                        static_style = clean;
                    } else {
                        let n_var = ensure_node_var(my_slot, env.patch_lines);
                        let q_idx = *env.num_count;
                        *env.num_count += 1;
                        env.patch_lines.push(format!(
                            "  patchStyle(ctx, {} + {q_idx}, {n_var}, {clean});",
                            env.ctx_cfg.qb_expr
                        ));
                    }
                }
            } else if attr.name == "class" || attr.name == "className" {
                if is_single_string_literal(&attr.code) {
                    let unq = unquote_string_literal(&attr.code)?;
                    static_style = env.style_table.register_normalized(&unq).to_string();
                } else {
                    let clean = erase_inline_focus_calls(&attr.code)?;
                    let terms = parse_class_term(&clean, env.style_table, env.ctx_cfg.fn_name)?;
                    let (is_stat_cls, style_expr) = lower_class_terms_to_style_expr(
                        &terms,
                        env.style_table,
                        env.extra_decls,
                        env.ctx_cfg.fn_name,
                    )?;
                    if is_stat_cls && !expr_references_any(&style_expr, env.dyn_names) {
                        static_style = style_expr;
                    } else {
                        let n_var = ensure_node_var(my_slot, env.patch_lines);
                        let q_idx = *env.num_count;
                        *env.num_count += 1;
                        env.patch_lines.push(format!(
                            "  patchStyle(ctx, {} + {q_idx}, {n_var}, {style_expr});",
                            env.ctx_cfg.qb_expr
                        ));
                    }
                }
            } else if attr.name == "hitRect" {
                if let Some(entries) = parse_style_object_entries(&attr.code, env.ctx_cfg.fn_name)?
                {
                    let mut rx = "0".to_owned();
                    let mut ry = "0".to_owned();
                    let mut rw = "1".to_owned();
                    let mut rh = "1".to_owned();
                    for (k, v) in entries {
                        let cv = erase_inline_focus_calls(&v)?;
                        match k.as_str() {
                            "x" | "left" => rx = cv,
                            "y" | "top" => ry = cv,
                            "w" | "width" => rw = cv,
                            "h" | "height" => rh = cv,
                            _ => {}
                        }
                    }
                    let combined = format!("{rx}, {ry}, {rw}, {rh}");
                    if !expr_references_any(&combined, env.dyn_names) {
                        static_ops.push(format!("  setNodeHitRect(ctx, {mount_var}, {combined});"));
                    } else {
                        let n_var = ensure_node_var(my_slot, env.patch_lines);
                        env.patch_lines
                            .push(format!("  setNodeHitRect(ctx, {n_var}, {combined});"));
                    }
                }
            } else if attr.name == "text" {
                let clean = erase_inline_focus_calls(&attr.code)?;
                if !dyn_attr {
                    static_ops.push(format!("  setStaticText(ctx, {mount_var}, {clean});"));
                } else {
                    let n_var = ensure_node_var(my_slot, env.patch_lines);
                    let s_idx = *env.str_count;
                    *env.str_count += 1;
                    if let Some(deps) = extract_template_literal_deps(&clean) {
                        if deps.len() == 1 {
                            let dep_slot = *env.str_count;
                            *env.str_count += 1;
                            env.patch_lines.push(format!(
                                "  if (checkDepSlot(ctx, {} + {dep_slot}, {})) {{ patchText(ctx, {} + {s_idx}, {n_var}, {clean}); }}",
                                env.ctx_cfg.sb_expr, deps[0], env.ctx_cfg.sb_expr
                            ));
                        } else if deps.len() == 2 {
                            let d0 = *env.str_count;
                            let d1 = d0 + 1;
                            *env.str_count += 2;
                            let v0 = format!("__td_{}_{s_idx}_0", env.ctx_cfg.uid);
                            let v1 = format!("__td_{}_{s_idx}_1", env.ctx_cfg.uid);
                            env.patch_lines.push(format!(
                                "  const {v0} = checkDepSlot(ctx, {} + {d0}, {});",
                                env.ctx_cfg.sb_expr, deps[0]
                            ));
                            env.patch_lines.push(format!(
                                "  const {v1} = checkDepSlot(ctx, {} + {d1}, {});",
                                env.ctx_cfg.sb_expr, deps[1]
                            ));
                            env.patch_lines.push(format!(
                                "  if ({v0} || {v1}) {{ patchText(ctx, {} + {s_idx}, {n_var}, {clean}); }}",
                                env.ctx_cfg.sb_expr
                            ));
                        } else {
                            env.patch_lines.push(format!(
                                "  patchText(ctx, {} + {s_idx}, {n_var}, {clean});",
                                env.ctx_cfg.sb_expr
                            ));
                        }
                    } else {
                        env.patch_lines.push(format!(
                            "  patchText(ctx, {} + {s_idx}, {n_var}, {clean});",
                            env.ctx_cfg.sb_expr
                        ));
                    }
                }
            } else if attr.name == "src" && el.tag == "Image" {
                let clean = erase_inline_focus_calls(&attr.code)?;
                if !dyn_attr {
                    static_ops.push(format!("  setStaticImage(ctx, {mount_var}, {clean});"));
                } else {
                    let n_var = ensure_node_var(my_slot, env.patch_lines);
                    let q_idx = *env.num_count;
                    *env.num_count += 1;
                    env.patch_lines.push(format!(
                        "  patchSessionImage(ctx, {} + {q_idx}, {n_var}, {clean});",
                        env.ctx_cfg.qb_expr
                    ));
                }
            } else if attr.name == "handle" && el.tag == "Image" {
                let clean = erase_inline_focus_calls(&attr.code)?;
                if !dyn_attr {
                    static_ops.push(format!(
                        "  setStaticImageHandle(ctx, {mount_var}, {clean});"
                    ));
                } else {
                    let n_var = ensure_node_var(my_slot, env.patch_lines);
                    let q_idx = *env.num_count;
                    *env.num_count += 1;
                    env.patch_lines.push(format!(
                        "  patchSessionImageHandle(ctx, {} + {q_idx}, {n_var}, {clean});",
                        env.ctx_cfg.qb_expr
                    ));
                }
            } else if attr.name == "onPress" {
                if let Some(ev_tx) = try_lower_jsx_event_tx(
                    &attr.code,
                    0,
                    env.dyn_refs,
                    &env.ctx_cfg.focus_scope,
                    env.elm,
                    env.extra_decls,
                    env.ctx_cfg.fn_name,
                )? {
                    let cap_base = *env.cap_count;
                    *env.cap_count += ev_tx.captured_exprs.len();
                    let elem_arg = ev_tx.row_index_ident.as_deref().unwrap_or("-1");
                    let cap_expr = if ev_tx.captured_exprs.is_empty() {
                        "0".to_owned()
                    } else {
                        format!("{} + {cap_base}", env.ctx_cfg.cb_expr)
                    };
                    if ev_tx.captured_exprs.is_empty() && ev_tx.row_index_ident.is_none() {
                        static_ops.push(format!(
                            "  bindNodePressStatic(ctx, {mount_var}, {}, {}, -1, 0);",
                            ev_tx.handler_const, env.ctx_cfg.inst_expr
                        ));
                    } else {
                        let n_var = ensure_node_var(my_slot, env.patch_lines);
                        for (ci, cexpr) in ev_tx.captured_exprs.iter().enumerate() {
                            let clean_c = erase_inline_focus_calls(cexpr)?;
                            env.patch_lines.push(format!(
                                "  setCapture(ctx, {} + {}, {clean_c});",
                                env.ctx_cfg.cb_expr,
                                cap_base + ci
                            ));
                        }
                        env.patch_lines.push(format!(
                            "  bindNodePressStatic(ctx, {n_var}, {}, {}, {elem_arg}, {cap_expr});",
                            ev_tx.handler_const, env.ctx_cfg.inst_expr
                        ));
                    }
                } else {
                    let clean = rewrite_tx_and_focus_exprs(
                        &attr.code,
                        env.ctx_cfg.fn_name,
                        env.ctx_cfg.inst_expr,
                        env.dyn_refs,
                        &env.ctx_cfg.focus_scope,
                        env.elm,
                        env.extra_decls,
                    )?;
                    if expr_references_any(&clean, env.dyn_names) {
                        let n_var = ensure_node_var(my_slot, env.patch_lines);
                        env.patch_lines
                            .push(format!("  bindNodePressFn(ctx, {n_var}, {clean});"));
                    } else {
                        static_ops.push(format!("  bindNodePressFn(ctx, {mount_var}, {clean});"));
                    }
                }
            } else if let Some((g_kind, ev_arity, binder_fn)) = gesture_meta(&attr.name) {
                if let Some(ev_tx) = try_lower_jsx_event_tx(
                    &attr.code,
                    ev_arity,
                    env.dyn_refs,
                    &env.ctx_cfg.focus_scope,
                    env.elm,
                    env.extra_decls,
                    env.ctx_cfg.fn_name,
                )? {
                    let cap_base = *env.cap_count;
                    *env.cap_count += ev_tx.captured_exprs.len();
                    let elem_arg = ev_tx.row_index_ident.as_deref().unwrap_or("-1");
                    let cap_expr = if ev_tx.captured_exprs.is_empty() {
                        "0".to_owned()
                    } else {
                        format!("{} + {cap_base}", env.ctx_cfg.cb_expr)
                    };
                    if ev_tx.captured_exprs.is_empty() && ev_tx.row_index_ident.is_none() {
                        static_ops.push(format!(
                            "  bindNodeGestureStatic(ctx, {mount_var}, {g_kind}, {}, {}, -1, 0);",
                            ev_tx.handler_const, env.ctx_cfg.inst_expr
                        ));
                    } else {
                        let n_var = ensure_node_var(my_slot, env.patch_lines);
                        for (ci, cexpr) in ev_tx.captured_exprs.iter().enumerate() {
                            let clean_c = erase_inline_focus_calls(cexpr)?;
                            env.patch_lines.push(format!(
                                "  setCapture(ctx, {} + {}, {clean_c});",
                                env.ctx_cfg.cb_expr,
                                cap_base + ci
                            ));
                        }
                        env.patch_lines.push(format!(
                            "  bindNodeGestureStatic(ctx, {n_var}, {g_kind}, {}, {}, {elem_arg}, {cap_expr});",
                            ev_tx.handler_const, env.ctx_cfg.inst_expr
                        ));
                    }
                } else {
                    let clean = rewrite_tx_and_focus_exprs(
                        &attr.code,
                        env.ctx_cfg.fn_name,
                        env.ctx_cfg.inst_expr,
                        env.dyn_refs,
                        &env.ctx_cfg.focus_scope,
                        env.elm,
                        env.extra_decls,
                    )?;
                    if expr_references_any(&clean, env.dyn_names) {
                        let n_var = ensure_node_var(my_slot, env.patch_lines);
                        env.patch_lines
                            .push(format!("  {binder_fn}(ctx, {n_var}, {clean});"));
                    } else {
                        static_ops.push(format!("  {binder_fn}(ctx, {mount_var}, {clean});"));
                    }
                }
            } else if let Some(sop) = emit_prop_write(
                env,
                ensure_node_var,
                my_slot,
                &mount_var,
                &attr.name,
                &attr.code,
            )? {
                static_ops.push(sop);
            }
        }

        env.mount_lines.push(format!(
            "  const {mount_var} = mountNode(ctx, {} + {my_slot}, {kind_const}, {parent_var}, {anchor_expr}, {static_style});",
            env.ctx_cfg.nb_expr
        ));
        env.mount_lines.extend(static_ops);

        if el.tag != "Text" {
            for child in &el.children {
                if let JsxNode::Element(cel) = child {
                    visit(env, ensure_node_var, cel, &mount_var, "0")?;
                }
            }
        }
        Ok(mount_var)
    }

    let mut env = VisitEnv {
        ctx_cfg,
        style_table,
        comp_registry,
        elm,
        counters,
        extra_decls,
        dyn_names: &dyn_names,
        dyn_refs: &dyn_refs,
        node_count: &mut node_count,
        num_count: &mut num_count,
        str_count: &mut str_count,
        cap_count: &mut cap_count,
        comp_call_count: &mut comp_call_count,
        mount_lines: &mut mount_lines,
        patch_lines: &mut patch_lines,
    };

    let root_mount_var = visit(
        &mut env,
        &mut ensure_node_var,
        root_el,
        "parentId",
        "anchorId",
    )?;
    Ok(CompiledSubtree {
        node_count,
        num_count,
        str_count,
        cap_count,
        root_mount_var,
        mount_lines,
        patch_lines,
    })
}

fn resolve_list_each_focus(
    raw_each: &str,
    idx_ident: &str,
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
) -> Result<(String, Option<ScopeFocusBinding>, Option<String>), String> {
    let unwrapped = try_unwrap_focus_call(raw_each)?;
    let clean = unwrapped
        .clone()
        .unwrap_or_else(|| strip_outer_parens(raw_each).to_owned());

    if let Some((base_id, arr_field)) = clean.split_once('.')
        && is_valid_ident(base_id.trim())
        && is_valid_ident(arr_field.trim())
        && let Some(base_b) = focus_scope.get(base_id.trim())
        && let Some(elem_ty) = elm.lookup_array_elem_type(&base_b.state_type, arr_field.trim())
    {
        // Determine whether `base_b` is Root or already a focused slice!
        let lens_tag = if base_b.fixed_lens_tag > 0
            && let Some(l) = elm.lenses.get((base_b.fixed_lens_tag - 1) as usize)
            && let LensPathKind::Field {
                root_type,
                field_name,
                slice_type,
            } = &l.kind
        {
            elm.register_lens(LensPathKind::NestedArrayElem {
                root_type: root_type.clone(),
                slice_field: field_name.clone(),
                slice_type: slice_type.clone(),
                arr_field: arr_field.trim().to_owned(),
                elem_type: elem_ty.clone(),
            })
        } else {
            // Deterministically check if `base_b.state_type` is a UNIQUE slice of some parent Root interface!
            let mut iface_names: Vec<&String> = elm.interfaces.keys().collect();
            iface_names.sort();
            let mut parent_slices: Vec<(String, String)> = Vec::new();
            for iname in iface_names {
                if let Some(fields) = elm.interfaces.get(iname) {
                    for (fname, fty) in fields {
                        if unwrap_focus_or_draft_type(fty).unwrap_or(fty) == base_b.state_type {
                            parent_slices.push((iname.clone(), fname.clone()));
                        }
                    }
                }
            }
            if parent_slices.len() == 1 {
                let (root_ty, slice_f) = parent_slices.into_iter().next().unwrap();
                elm.register_lens(LensPathKind::NestedArrayElem {
                    root_type: root_ty,
                    slice_field: slice_f,
                    slice_type: base_b.state_type.clone(),
                    arr_field: arr_field.trim().to_owned(),
                    elem_type: elem_ty.clone(),
                })
            } else {
                elm.register_lens(LensPathKind::RootArrayElem {
                    root_type: base_b.state_type.clone(),
                    arr_field: arr_field.trim().to_owned(),
                    elem_type: elem_ty.clone(),
                })
            }
        };

        return Ok((
            clean,
            Some(ScopeFocusBinding {
                state_type: elem_ty.clone(),
                fixed_lens_tag: lens_tag,
                row_index_ident: Some(idx_ident.to_owned()),
            }),
            Some(elem_ty),
        ));
    }

    let clean_erased = erase_inline_focus_calls(&clean)?;
    let inferred = if let Some((b, f)) = clean_erased.split_once('.')
        && let Some(bb) = focus_scope.get(b.trim())
    {
        elm.lookup_array_elem_type(&bb.state_type, f.trim())
            .or_else(|| {
                elm.lookup_field_type(&bb.state_type, f.trim())
                    .and_then(|t| extract_array_elem_type(&t))
            })
    } else {
        None
    };
    Ok((clean_erased, None, inferred))
}

#[allow(clippy::too_many_arguments)]
fn build_child_component_call(
    tag: &str,
    attrs: &[JsxAttr],
    child_inst_expr: &str,
    comp_registry: &FxHashMap<String, ComponentParamAnalysis>,
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    dyn_refs: &[(&str, &str)],
    parent_inst_expr: &str,
    elm: &mut ElmRegistry,
    extra_decls: &mut Vec<String>,
    caller_fn: &str,
) -> Result<(Vec<String>, Option<String>), String> {
    let mut lowered_attr_map: FxHashMap<String, (String, Option<i32>, Option<String>)> =
        FxHashMap::default();
    let mut ordered_vals = Vec::with_capacity(attrs.len());

    for a in attrs {
        // Check if attribute value is `$focus(...)` or references a row focus binding!
        let trimmed = strip_outer_parens(&a.code);
        if let Some(fb) = focus_scope.get(trimmed) {
            lowered_attr_map.insert(
                a.name.clone(),
                (
                    trimmed.to_owned(),
                    if fb.fixed_lens_tag > 0 {
                        Some(fb.fixed_lens_tag)
                    } else {
                        None
                    },
                    fb.row_index_ident.clone(),
                ),
            );
            ordered_vals.push((
                a.name.clone(),
                trimmed.to_owned(),
                if fb.fixed_lens_tag > 0 {
                    Some(fb.fixed_lens_tag)
                } else {
                    None
                },
                fb.row_index_ident.clone(),
            ));
            continue;
        }
        let (unwrapped, lens_tag) = resolve_focus_arg_expr(&a.code, focus_scope, elm)?;
        let final_code = if lens_tag.is_some() {
            unwrapped
        } else {
            rewrite_tx_and_focus_exprs(
                &a.code,
                caller_fn,
                parent_inst_expr,
                dyn_refs,
                focus_scope,
                elm,
                extra_decls,
            )?
        };
        lowered_attr_map.insert(a.name.clone(), (final_code.clone(), lens_tag, None));
        ordered_vals.push((a.name.clone(), final_code, lens_tag, None));
    }

    let mut focus_meta_stmt = None;
    for (_, _, ltag, ridx) in &ordered_vals {
        if ltag.is_some() || ridx.is_some() {
            let tag_code = ltag.unwrap_or(0);
            let idx_code = ridx.as_deref().unwrap_or("-1");
            focus_meta_stmt = Some(format!(
                "setInstFocusMeta(ctx, {child_inst_expr}, {tag_code}, {idx_code});"
            ));
            break;
        }
    }

    let Some(meta) = comp_registry.get(tag) else {
        let mut args: Vec<String> = ordered_vals.into_iter().map(|(_, v, _, _)| v).collect();
        args.push("ctx".to_owned());
        args.push(child_inst_expr.to_owned());
        return Ok((args, focus_meta_stmt));
    };

    // 1. Flattened positional register ABI (`0` props object allocation!)
    if let Some((_, fields)) = &meta.flattened_props {
        let mut args = Vec::with_capacity(fields.len() + 2);
        for (fname, _) in fields {
            let val = lowered_attr_map
                .get(fname)
                .map(|(c, _, _)| c.clone())
                .unwrap_or_else(|| "undefined as never".to_owned());
            args.push(val);
        }
        args.push("ctx".to_owned());
        args.push(child_inst_expr.to_owned());
        return Ok((args, focus_meta_stmt));
    }

    let non_ctx = &meta.non_ctx_params;
    if non_ctx.is_empty() {
        return Ok((
            vec!["ctx".to_owned(), child_inst_expr.to_owned()],
            focus_meta_stmt,
        ));
    }
    if non_ctx.len() == 1 {
        let p0 = &non_ctx[0];
        if !p0.is_destructured
            && attrs.len() == 1
            && (meta.has_explicit_ctx || meta.primary_focus.is_some() || attrs[0].name == p0.name)
        {
            return Ok((
                vec![
                    ordered_vals[0].1.clone(),
                    "ctx".to_owned(),
                    child_inst_expr.to_owned(),
                ],
                focus_meta_stmt,
            ));
        }
        let obj_fields: Vec<String> = ordered_vals
            .into_iter()
            .map(|(k, v, _, _)| format!("{k}: {v}"))
            .collect();
        return Ok((
            vec![
                format!("{{ {} }}", obj_fields.join(", ")),
                "ctx".to_owned(),
                child_inst_expr.to_owned(),
            ],
            focus_meta_stmt,
        ));
    }

    // Multi-parameter component: match attributes by parameter name
    let all_named = non_ctx
        .iter()
        .all(|p| !p.is_destructured && lowered_attr_map.contains_key(&p.name));
    let mut args: Vec<String> = if all_named && attrs.len() == non_ctx.len() {
        non_ctx
            .iter()
            .map(|p| lowered_attr_map.get(&p.name).unwrap().0.clone())
            .collect()
    } else {
        ordered_vals.into_iter().map(|(_, v, _, _)| v).collect()
    };
    args.push("ctx".to_owned());
    args.push(child_inst_expr.to_owned());
    Ok((args, focus_meta_stmt))
}

fn parse_list_callback(
    cb_src: &str,
    fn_name: &str,
    tag_label: &str,
) -> Result<(String, String, String), String> {
    let s = cb_src.trim();
    if s.starts_with('(') {
        let close_p = find_matching_delim(s, 0, b'(', b')')?;
        let params_inner = s[1..close_p].trim();
        let rest = &s[close_p + 1..];
        let arrow_idx = rest
            .find("=>")
            .ok_or_else(|| format!("expected `=>` in <{tag_label}> callback in {fn_name}"))?;
        let raw_params = split_top_level_args(params_inner)?;
        let item_param = raw_params
            .first()
            .cloned()
            .unwrap_or_else(|| "_item: unknown".to_owned());
        let index_param = raw_params
            .get(1)
            .cloned()
            .unwrap_or_else(|| "_idx: number".to_owned());
        let body = rest[arrow_idx + 2..].trim().to_owned();
        return Ok((item_param, index_param, body));
    }
    if let Some(arrow_idx) = s.find("=>") {
        let item_p = s[..arrow_idx].trim();
        if is_valid_ident(item_p) {
            return Ok((
                item_p.to_owned(),
                "_idx: number".to_owned(),
                s[arrow_idx + 2..].trim().to_owned(),
            ));
        }
    }
    Err(format!(
        "expected arrow function inside <{tag_label}> in {fn_name}, got: {cb_src}"
    ))
}

fn extract_return_or_root_jsx(body_or_expr: &str) -> Result<(String, String, JsxElement), String> {
    let search = strip_outer_parens(body_or_expr.trim());
    if search.starts_with('<') {
        let (root, _) = parse_jsx_at(search, 0)?;
        return Ok((String::new(), String::new(), root));
    }
    if search.starts_with('{') && search.ends_with('}') {
        let inner = &search[1..search.len() - 1];
        let span = find_jsx_return_in_body(inner)
            .ok_or_else(|| "expected JSX return inside list callback block".to_owned())?;
        let (root, end_pos) = parse_jsx_at(inner, span.jsx_start)?;
        let mut after_pos = end_pos;
        let ib = inner.as_bytes();
        while after_pos < ib.len() && ib[after_pos].is_ascii_whitespace() {
            after_pos += 1;
        }
        if span.has_paren && after_pos < ib.len() && ib[after_pos] == b')' {
            after_pos += 1;
        }
        while after_pos < ib.len() && ib[after_pos].is_ascii_whitespace() {
            after_pos += 1;
        }
        if after_pos < ib.len() && ib[after_pos] == b';' {
            after_pos += 1;
        }
        return Ok((
            inner[..span.ret_start].to_owned(),
            inner[after_pos..].to_owned(),
            root,
        ));
    }
    Err(format!("unsupported list callback body: {body_or_expr}"))
}

fn parse_style_object_entries(
    code: &str,
    fn_name: &str,
) -> Result<Option<Vec<(String, String)>>, String> {
    let trimmed = code.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Ok(None);
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let raw_props = split_top_level_args(inner)?;
    let mut entries = Vec::with_capacity(raw_props.len());
    for prop in raw_props {
        if prop.starts_with("...") {
            return Err(format!(
                "object spread inside inline style/hitRect `{prop}` is not supported in {fn_name}"
            ));
        }
        let pb = prop.as_bytes();
        let mut colon_pos: Option<usize> = None;
        let mut p = 0usize;
        let mut par = 0i32;
        let mut br = 0i32;
        let mut bk = 0i32;
        let mut q_depth = 0i32;
        while p < pb.len() {
            let next = skip_string_or_comment(&prop, p)?;
            if next != p {
                p = next;
                continue;
            }
            match pb[p] {
                b'(' => par += 1,
                b')' => par = (par - 1).max(0),
                b'{' => br += 1,
                b'}' => br = (br - 1).max(0),
                b'[' => bk += 1,
                b']' => bk = (bk - 1).max(0),
                b'?' if par == 0 && br == 0 && bk == 0 => q_depth += 1,
                b':' if par == 0 && br == 0 && bk == 0 => {
                    if q_depth > 0 {
                        q_depth -= 1;
                    } else {
                        colon_pos = Some(p);
                        break;
                    }
                }
                _ => {}
            }
            p += 1;
        }
        if let Some(cp) = colon_pos {
            let raw_key = prop[..cp].trim();
            let key = if is_single_string_literal(raw_key) {
                unquote_string_literal(raw_key)?
            } else {
                raw_key.to_owned()
            };
            let val_expr = prop[cp + 1..].trim().to_owned();
            entries.push((key, val_expr));
        } else {
            if !is_valid_ident(&prop) {
                return Err(format!(
                    "invalid shorthand property `{prop}` in object prop in {fn_name}"
                ));
            }
            entries.push((prop.clone(), prop));
        }
    }
    Ok(Some(entries))
}

fn is_pure_scalar_dep_expr(expr_raw: &str) -> bool {
    let expr = strip_outer_parens(expr_raw);
    if expr.is_empty()
        || expr.contains("++")
        || expr.contains("--")
        || expr.contains("=>")
        || expr.contains("new ")
    {
        return false;
    }
    let bytes = expr.as_bytes();
    let mut p = 0usize;
    while p < bytes.len() {
        if let Ok(next) = skip_string_or_comment(expr, p)
            && next != p
        {
            p = next;
            continue;
        }
        if bytes[p] == b'(' {
            let prefix = expr[..p].trim_end();
            let last_b = prefix.as_bytes().last().copied().unwrap_or(0);
            if is_ident_continue(last_b) || last_b == b']' || last_b == b')' {
                let ok_math = [
                    "Math.round",
                    "Math.floor",
                    "Math.ceil",
                    "Math.abs",
                    "Math.trunc",
                    "Math.min",
                    "Math.max",
                    "Math.sin",
                    "Math.cos",
                    "Math.sqrt",
                ]
                .iter()
                .any(|m| prefix.ends_with(m));
                if !ok_math {
                    return false;
                }
            }
        }
        p += 1;
    }
    true
}

fn extract_template_literal_deps(expr_raw: &str) -> Option<Vec<String>> {
    let s = expr_raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'`' || bytes[bytes.len() - 1] != b'`' {
        return None;
    }
    let mut interps = Vec::new();
    let mut p = 1usize;
    while p < bytes.len() - 1 {
        if bytes[p] == b'\\' {
            p += 2;
            continue;
        }
        if bytes[p] == b'`' {
            return None;
        }
        if bytes[p] == b'$' && p + 1 < bytes.len() && bytes[p + 1] == b'{' {
            let close_br = find_matching_delim(s, p + 1, b'{', b'}').ok()?;
            interps.push(s[p + 2..close_br].trim().to_owned());
            p = close_br + 1;
            continue;
        }
        p += 1;
    }
    if interps.is_empty() || interps.len() > 2 {
        return None;
    }
    let mut deps = Vec::with_capacity(interps.len());
    for interp in interps {
        let candidate = if let Some(dot_pos) = interp.rfind(".toFixed(")
            && interp.ends_with(')')
        {
            interp[..dot_pos].trim()
        } else {
            interp.as_str()
        };
        if !is_pure_scalar_dep_expr(candidate) {
            return None;
        }
        deps.push(candidate.to_owned());
    }
    Some(deps)
}

/// Rewrites Tier-2 `const [val, setVal] = useTransient(initExpr)` inside a component prefix body
/// into zero-closure/instance-indexed `readTransient` / `writeTransient` calls!
fn rewrite_use_transient_hooks(prefix_body: &str) -> Result<(String, usize), String> {
    if !prefix_body.contains("useTransient") {
        return Ok((prefix_body.to_owned(), 0));
    }
    let mut out = String::with_capacity(prefix_body.len() + 128);
    let mut tr_count = 0usize;
    for line in prefix_body.split('\n') {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("const [")
            && let Some((lhs_pair, after_bk)) = rest.split_once(']')
            && after_bk.contains("useTransient")
            && let Some(eq_idx) = after_bk.find('=')
        {
            let rhs = after_bk[eq_idx + 1..].trim().trim_end_matches(';').trim();
            if rhs.starts_with("useTransient") {
                let open_p = rhs
                    .find('(')
                    .ok_or_else(|| "expected `(` in useTransient(...)".to_owned())?;
                let close_p = find_matching_delim(rhs, open_p, b'(', b')')?;
                let init_expr = rhs[open_p + 1..close_p].trim();
                let names: Vec<&str> = lhs_pair.split(',').map(str::trim).collect();
                if names.len() == 2 && is_valid_ident(names[0]) && is_valid_ident(names[1]) {
                    let getter = names[0];
                    let setter = names[1];
                    let slot = tr_count;
                    tr_count += 1;
                    out.push_str(&format!(
                        "  const {getter} = readTransient(ctx, __inst, {slot}, {init_expr});\n  const {setter} = (__v: typeof {getter}): void => {{ writeTransient(ctx, __inst, {slot}, __v); }};\n"
                    ));
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    Ok((out, tr_count))
}

#[allow(clippy::too_many_arguments)]
fn lower_jsx_view_function(
    fn_info: &TopLevelFn,
    head_before_body: &str,
    raw_body_src: &str,
    style_table: &mut StyleTable,
    comp_registry: &FxHashMap<String, ComponentParamAnalysis>,
    elm: &mut ElmRegistry,
    target: UiTarget,
) -> Result<Option<String>, String> {
    if find_jsx_return_in_body(raw_body_src).is_none() {
        return Ok(None);
    }
    let param_meta = comp_registry
        .get(&fn_info.fn_name)
        .cloned()
        .unwrap_or_else(|| {
            let specs = parse_param_spec_list(&fn_info.params_str).unwrap_or_default();
            analyze_component_params(&specs, raw_body_src, elm)
        });

    let body_rewritten = if let Some((ref p_ident, ref fields)) = param_meta.flattened_props {
        rewrite_flattened_prop_accesses(raw_body_src, p_ident, fields)
    } else {
        raw_body_src.to_owned()
    };

    let ret_span = find_jsx_return_in_body(&body_rewritten)
        .ok_or_else(|| format!("internal JSX return span lost in {}", fn_info.fn_name))?;
    let (root_el, end_pos) = parse_jsx_at(&body_rewritten, ret_span.jsx_start)?;
    let bytes = body_rewritten.as_bytes();
    let mut after_pos = end_pos;
    while after_pos < bytes.len() && bytes[after_pos].is_ascii_whitespace() {
        after_pos += 1;
    }
    if ret_span.has_paren {
        if after_pos >= bytes.len() || bytes[after_pos] != b')' {
            return Err(format!(
                "expected `)` after JSX return in {}",
                fn_info.fn_name
            ));
        }
        after_pos += 1;
    }
    while after_pos < bytes.len() && bytes[after_pos].is_ascii_whitespace() {
        after_pos += 1;
    }
    if after_pos < bytes.len() && bytes[after_pos] == b';' {
        after_pos += 1;
    }

    let raw_prefix = &body_rewritten[..ret_span.ret_start];
    let raw_suffix = &body_rewritten[after_pos..];
    let (prefix_with_tr, transient_count) = rewrite_use_transient_hooks(raw_prefix)?;

    let comp_const = if param_meta.has_explicit_slots {
        None
    } else {
        Some(format!("__COMP_{}", fn_info.fn_name))
    };

    let mut focus_scope = FxHashMap::default();
    for p in &param_meta.non_ctx_params {
        if !p.is_destructured
            && let Some(raw_ty) = &p.type_ann
            && let Some(inner) = unwrap_focus_or_draft_type(raw_ty)
        {
            focus_scope.insert(
                p.name.clone(),
                ScopeFocusBinding {
                    state_type: inner.to_owned(),
                    fixed_lens_tag: 0,
                    row_index_ident: None,
                },
            );
        }
    }

    let mut dyn_vars = if let Some((_, ref fields)) = param_meta.flattened_props {
        fields
            .iter()
            .map(|(fname, fty)| (format!("__p_{fname}"), fty.clone()))
            .collect()
    } else {
        param_meta.dynamic_vars.clone()
    };
    for loc in extract_local_names(&prefix_with_tr) {
        if !dyn_vars.iter().any(|(n, _)| n == &loc) {
            dyn_vars.push((loc, "unknown".to_owned()));
        }
    }

    let mut extra_decls = Vec::new();
    let mut counters = SubtreeCounters {
        shows: 0,
        lists: 0,
        switches: 0,
        slots: 0,
    };

    let dyn_refs: Vec<(&str, &str)> = dyn_vars
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    let clean_prefix = rewrite_tx_and_focus_exprs(
        &prefix_with_tr,
        &fn_info.fn_name,
        if param_meta.has_explicit_slots {
            "-1"
        } else {
            "__inst"
        },
        &dyn_refs,
        &focus_scope,
        elm,
        &mut extra_decls,
    )?;
    let clean_suffix = rewrite_tx_and_focus_exprs(
        raw_suffix,
        &fn_info.fn_name,
        if param_meta.has_explicit_slots {
            "-1"
        } else {
            "__inst"
        },
        &dyn_refs,
        &focus_scope,
        elm,
        &mut extra_decls,
    )?;

    let sub_ctx = SubtreeContext {
        fn_name: &fn_info.fn_name,
        comp_const: comp_const.as_deref(),
        target,
        uid: "r".to_owned(),
        nb_expr: "nb".to_owned(),
        qb_expr: "qb".to_owned(),
        sb_expr: "sb".to_owned(),
        cb_expr: "__cb".to_owned(),
        sh_base_expr: "__shBase",
        ls_base_expr: "__lsBase",
        inst_expr: if param_meta.has_explicit_slots {
            "-1"
        } else {
            "__inst"
        },
        dynamic_vars: dyn_vars,
        focus_scope,
    };

    let compiled = compile_subtree(
        &root_el,
        &sub_ctx,
        style_table,
        comp_registry,
        elm,
        &mut counters,
        &mut extra_decls,
    )?;

    let fn_name = &fn_info.fn_name;
    if param_meta.has_explicit_slots {
        let mut lines = extra_decls;
        lines.push(format!(
            "const NODES_{fn_name}: number = {};",
            compiled.node_count
        ));
        lines.push(format!(
            "const NUMS_{fn_name}: number = {};",
            compiled.num_count
        ));
        lines.push(format!(
            "const STRS_{fn_name}: number = {};",
            compiled.str_count
        ));
        lines.push(format!(
            "function mount_{fn_name}(ctx: number, parentId: number, anchorId: number, nb: number, qb: number, sb: number): number {{"
        ));
        lines.extend(compiled.mount_lines);
        lines.push(format!("  return {};", compiled.root_mount_var));
        lines.push("}".to_owned());
        lines.push(format!("{head_before_body}{{{clean_prefix}"));
        lines.extend(compiled.patch_lines);
        lines.push(format!("{clean_suffix}}}"));
        return Ok(Some(lines.join("\n")));
    }

    let cc = comp_const.as_ref().unwrap();
    let mut mount_loads = Vec::new();
    if compiled.node_count > 0 {
        mount_loads.push("  const nb = instNodeBase(ctx, __inst);".to_owned());
    }
    if compiled.num_count > 0 {
        mount_loads.push("  const qb = instNumBase(ctx, __inst);".to_owned());
    }
    if compiled.str_count > 0 {
        mount_loads.push("  const sb = instStrBase(ctx, __inst);".to_owned());
    }
    if compiled.cap_count > 0 {
        mount_loads.push("  const __cb = instCapBase(ctx, __inst);".to_owned());
    }
    if counters.shows > 0 {
        mount_loads.push("  const __shBase = instShowBase(ctx, __inst);".to_owned());
    }
    if counters.lists > 0 {
        mount_loads.push("  const __lsBase = instListBase(ctx, __inst);".to_owned());
    }

    let mut slot_loads = Vec::new();
    if !param_meta.has_explicit_ctx {
        slot_loads.push(
            "  const ctx: number = __ctxArg !== undefined ? __ctxArg : activeSession();".to_owned(),
        );
    } else if param_meta.ctx_param_name.as_deref() == Some("_ctx") {
        slot_loads.push("  const ctx: number = _ctx;".to_owned());
    }
    slot_loads.push(format!(
        "  const __inst: number = __instArg !== undefined && __instArg >= 0 ? __instArg : rootCompInstance(ctx, {cc});"
    ));

    // O(1) `DirtyPathMask` Subtree Skip Guard for focused slice sub-components (`Focus<SubState>`)!
    if let Some((_, ref slice_ty)) = param_meta.primary_focus
        && !param_meta.uses_slot
    {
        let (plo, phi) = elm.path_bits_for_slice_type(slice_ty);
        if (plo, phi) != (ALL_PATHS_DIRTY, ALL_PATHS_DIRTY) {
            slot_loads.push(format!(
                "  if (shouldSkipSubtree(ctx, __inst, {plo}, {phi})) {{ return; }}"
            ));
        }
    }

    if compiled.node_count > 0 {
        slot_loads.push("  const nb = instNodeBase(ctx, __inst);".to_owned());
    }
    if compiled.num_count > 0 {
        slot_loads.push("  const qb = instNumBase(ctx, __inst);".to_owned());
    }
    if compiled.str_count > 0 {
        slot_loads.push("  const sb = instStrBase(ctx, __inst);".to_owned());
    }
    if compiled.cap_count > 0 {
        slot_loads.push("  const __cb = instCapBase(ctx, __inst);".to_owned());
    }
    if counters.shows > 0 {
        slot_loads.push("  const __shBase = instShowBase(ctx, __inst);".to_owned());
    }
    if counters.lists > 0 {
        slot_loads.push("  const __lsBase = instListBase(ctx, __inst);".to_owned());
    }

    let new_params = if let Some((_, ref fields)) = param_meta.flattened_props {
        let mut flat: Vec<String> = fields
            .iter()
            .map(|(fname, fty)| format!("__p_{fname}: {fty}"))
            .collect();
        flat.push("__ctxArg?: number".to_owned());
        flat.push("__instArg?: number".to_owned());
        flat.join(", ")
    } else if let Some((ref f_ident, ref f_ty)) = param_meta.primary_focus {
        // Preserve exact `PackedStruct` parameter type `: SubState` so `typescript.rs` + `perceus.rs`
        // proves `STATE_BORROWED_PARAM` (`TREE_BORROW`) directly!
        format!("{f_ident}: {f_ty}, __ctxArg?: number, __instArg?: number")
    } else {
        let unwrapped_params = replace_focus_types_in_fn_header(fn_info.params_str.trim());
        let trimmed = unwrapped_params.trim();
        if param_meta.has_explicit_ctx {
            format!("{trimmed}, __instArg?: number")
        } else if !trimmed.is_empty() {
            format!("{trimmed}, __ctxArg?: number, __instArg?: number")
        } else {
            "__ctxArg?: number, __instArg?: number".to_owned()
        }
    };

    let alloc_call = format!(
        "allocCompInstance(ctx, {cc}, __parentSlot, {}, {}, {}, {}, {}, {}, {transient_count}, {}, __parentInst)",
        compiled.node_count,
        compiled.num_count,
        compiled.str_count,
        counters.shows,
        counters.lists,
        compiled.cap_count,
        counters.slots
    );

    let mut out_lines = extra_decls;
    out_lines.push(format!("const {cc}: number = registerCompiledComponent();"));
    out_lines.push(format!(
        "const NODES_{fn_name}: number = {};",
        compiled.node_count
    ));
    out_lines.push(format!(
        "const NUMS_{fn_name}: number = {};",
        compiled.num_count
    ));
    out_lines.push(format!(
        "const STRS_{fn_name}: number = {};",
        compiled.str_count
    ));
    if counters.slots > 0 || param_meta.uses_slot {
        out_lines.push(format!(
            "function alloc_{fn_name}(ctx: number, __parentSlot: number = -1, __parentInst: number = -1): number {{\n  return {alloc_call};\n}}"
        ));
    }
    out_lines.push(format!(
        "function mount_{fn_name}(ctx: number, parentId: number = ROOT_NODE_ID, anchorId: number = 0, __parentSlot: number = -1, __parentInst: number = -1): number {{"
    ));
    out_lines.push(format!("  const __inst = {alloc_call};"));
    out_lines.extend(mount_loads);
    out_lines.extend(compiled.mount_lines);
    out_lines.push(format!("  return {};", compiled.root_mount_var));
    out_lines.push("}".to_owned());
    out_lines.push(format!("function {fn_name}({new_params}): void {{"));
    out_lines.extend(slot_loads);
    out_lines.push(clean_prefix);
    out_lines.extend(compiled.patch_lines);
    out_lines.push(format!("{clean_suffix}}}"));
    out_lines.push(format!("registerViewMounter({fn_name}, mount_{fn_name});"));
    Ok(Some(out_lines.join("\n")))
}
