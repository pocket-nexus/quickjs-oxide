//! Composable FBIP Elm (`$focus`, `$tx`, `defineTx`, `bindTx`) AST/HIR lowering
//! and typed Perceus stepper synthesis.

use oxide_core::{FxHashMap, FxHashSet};

use crate::engine::compiler::lexer::Punctuator;

use super::tokens::{
    ParamSpec, UiTokKind, collect_referenced_candidates, find_matching_delim, is_ident_continue,
    is_ident_start, is_valid_ident, parse_param_spec_list, skip_string_or_comment,
    split_top_level_args, strip_outer_parens, tokenize_ui,
};

pub(super) const ALL_PATHS_DIRTY: u32 = 0x7fff_ffff;

#[derive(Clone, Debug)]
pub(super) struct NamedTxMeta {
    pub fn_name: String,
    pub state_type: String,
    pub runtime_param_types: Vec<String>,
    pub has_fx: bool,
    pub dirty_fields: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum LensPathKind {
    /// `root.<field>` (`PackedStruct` slice).
    Field {
        root_type: String,
        field_name: String,
        slice_type: String,
    },
    /// `root.<arr_field>[elem_idx]` (array element on root).
    RootArrayElem {
        root_type: String,
        arr_field: String,
        elem_type: String,
    },
    /// `root.<slice_field>.<arr_field>[elem_idx]` (array element inside a focused slice).
    NestedArrayElem {
        root_type: String,
        slice_field: String,
        slice_type: String,
        arr_field: String,
        elem_type: String,
    },
}

#[derive(Clone, Debug)]
pub(super) struct LensInstanceDef {
    pub tag: i32,
    pub kind: LensPathKind,
    pub path_lo: u32,
    pub path_hi: u32,
}

#[derive(Clone, Debug)]
pub(super) struct RegisteredTx {
    pub tx_id: i32,
    pub fn_name: String,
    pub target_state_type: String,
    /// Optional explicit lens tag when statically known at the `$tx` site; `0` means dispatch via `queuedTxLensTag` or root type match.
    pub fixed_lens_tag: i32,
    pub num_total_args: usize, // cap_count + ev_arg_count (max 3 queued args)
    pub has_fx: bool,
}

#[derive(Clone)]
pub(super) struct ElmRegistry {
    pub interfaces: FxHashMap<String, Vec<(String, String)>>,
    pub named_txs: FxHashMap<String, NamedTxMeta>,
    pub field_path_bits: FxHashMap<String, (u32, u32)>,
    next_path_bit: u32,
    pub lenses: Vec<LensInstanceDef>,
    lens_by_kind: FxHashMap<LensPathKind, i32>,
    pub txs: Vec<RegisteredTx>,
    next_tx_id: i32,
    pub handler_counter: usize,
    pub step_counter: usize,
    pub trig_counter: usize,
}

impl ElmRegistry {
    pub fn new() -> Self {
        Self {
            interfaces: FxHashMap::default(),
            named_txs: FxHashMap::default(),
            field_path_bits: FxHashMap::default(),
            next_path_bit: 0,
            lenses: Vec::new(),
            lens_by_kind: FxHashMap::default(),
            txs: Vec::new(),
            next_tx_id: 1,
            handler_counter: 0,
            step_counter: 0,
            trig_counter: 0,
        }
    }

    pub fn path_bits_for_field(&mut self, field: &str) -> (u32, u32) {
        if let Some(&bits) = self.field_path_bits.get(field) {
            return bits;
        }
        let idx = self.next_path_bit % 62;
        self.next_path_bit += 1;
        let bits = if idx < 31 {
            (1u32 << idx, 0u32)
        } else {
            (0u32, 1u32 << (idx - 31))
        };
        self.field_path_bits.insert(field.to_owned(), bits);
        bits
    }

    pub fn path_bits_for_fields(&mut self, fields: &[String]) -> (u32, u32) {
        if fields.is_empty() {
            return (ALL_PATHS_DIRTY, ALL_PATHS_DIRTY);
        }
        let mut lo = 0u32;
        let mut hi = 0u32;
        for f in fields {
            let (fl, fh) = self.path_bits_for_field(f);
            lo |= fl;
            hi |= fh;
        }
        (lo, hi)
    }

    pub fn path_bits_for_slice_type(&mut self, slice_type: &str) -> (u32, u32) {
        // Find all fields across known interfaces whose type matches `slice_type`
        let mut matching_fields = Vec::new();
        for fields in self.interfaces.values() {
            for (fname, ftype) in fields {
                let clean = unwrap_focus_or_draft_type(ftype).unwrap_or(ftype);
                if clean == slice_type {
                    matching_fields.push(fname.clone());
                }
            }
        }
        if matching_fields.is_empty() {
            (ALL_PATHS_DIRTY, ALL_PATHS_DIRTY)
        } else {
            self.path_bits_for_fields(&matching_fields)
        }
    }

    pub fn register_lens(&mut self, kind: LensPathKind) -> i32 {
        if let Some(&tag) = self.lens_by_kind.get(&kind) {
            return tag;
        }
        let (path_lo, path_hi) = match &kind {
            LensPathKind::Field { field_name, .. } => self.path_bits_for_field(field_name),
            LensPathKind::RootArrayElem { arr_field, .. } => self.path_bits_for_field(arr_field),
            LensPathKind::NestedArrayElem { slice_field, .. } => {
                self.path_bits_for_field(slice_field)
            }
        };
        let tag = (self.lenses.len() as i32) + 1;
        self.lens_by_kind.insert(kind.clone(), tag);
        self.lenses.push(LensInstanceDef {
            tag,
            kind,
            path_lo,
            path_hi,
        });
        tag
    }

    pub fn lookup_field_type(&self, parent_type: &str, field: &str) -> Option<String> {
        let fields = self.interfaces.get(parent_type)?;
        for (fname, ftype) in fields {
            if fname == field {
                return Some(ftype.clone());
            }
        }
        None
    }

    pub fn lookup_array_elem_type(&self, parent_type: &str, arr_field: &str) -> Option<String> {
        let raw_ty = self.lookup_field_type(parent_type, arr_field)?;
        extract_array_elem_type(&raw_ty)
    }

    pub fn alloc_tx(&mut self, mut tx: RegisteredTx) -> i32 {
        for existing in &self.txs {
            if existing.fn_name == tx.fn_name
                && existing.target_state_type == tx.target_state_type
                && existing.fixed_lens_tag == tx.fixed_lens_tag
                && existing.num_total_args == tx.num_total_args
                && existing.has_fx == tx.has_fx
            {
                return existing.tx_id;
            }
        }
        let id = self.next_tx_id;
        self.next_tx_id += 1;
        tx.tx_id = id;
        self.txs.push(tx);
        id
    }
}

pub(super) fn unwrap_focus_or_draft_type(ty: &str) -> Option<&str> {
    let t = ty.trim();
    for wrapper in ["Focus", "Draft", "Readonly", "DeepReadonly"] {
        if let Some(rest) = t.strip_prefix(wrapper) {
            let rest = rest.trim_start();
            if rest.starts_with('<') && rest.ends_with('>') {
                return Some(rest[1..rest.len() - 1].trim());
            }
        }
    }
    None
}

pub(super) fn extract_array_elem_type(ty: &str) -> Option<String> {
    let mut t = ty.trim();
    if let Some(inner) = unwrap_focus_or_draft_type(t) {
        t = inner;
    }
    t = t.strip_prefix("readonly ").unwrap_or(t).trim();
    if let Some(elem) = t.strip_suffix("[]") {
        return Some(elem.trim().to_owned());
    }
    for prefix in ["Array", "ReadonlyArray"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if rest.starts_with('<') && rest.ends_with('>') {
                return Some(rest[1..rest.len() - 1].trim().to_owned());
            }
        }
    }
    None
}

/// Rewrites all `const name = defineTx(...)` declarations in `src` into typed pure Perceus
/// functions `function name(d: State, ...): State { ... }` and records them in `elm.named_txs`.
pub(super) fn transform_define_tx_in_module(
    src: &str,
    elm: &mut ElmRegistry,
) -> Result<String, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 256);
    let mut last_emit = 0usize;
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
        if brace_depth == 0
            && let Some(matched) = try_match_define_tx_decl(src, p)?
        {
            out.push_str(&src[last_emit..matched.decl_start]);
            let lowered = lower_define_tx_decl(&matched, elm)?;
            out.push_str(&lowered);
            last_emit = matched.decl_end;
            p = matched.decl_end;
            continue;
        }
        let c = src[p..].chars().next().unwrap();
        p += c.len_utf8();
    }
    out.push_str(&src[last_emit..]);
    Ok(out)
}

struct DefineTxMatch {
    decl_start: usize,
    decl_end: usize,
    is_exported: bool,
    fn_name: String,
    generic_state_type: Option<String>,
    recipe_src: String,
}

fn try_match_define_tx_decl(src: &str, start: usize) -> Result<Option<DefineTxMatch>, String> {
    let prev = if start > 0 {
        src.as_bytes()[start - 1]
    } else {
        b'\n'
    };
    if is_ident_continue(prev) {
        return Ok(None);
    }
    let rest = &src[start..];
    let (is_exported, after_exp) = if let Some(r) = rest.strip_prefix("export") {
        if r.as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_whitespace())
        {
            return Ok(None);
        }
        (true, r.trim_start())
    } else {
        (false, rest)
    };
    let Some(after_const) = after_exp.strip_prefix("const") else {
        return Ok(None);
    };
    if after_const
        .as_bytes()
        .first()
        .is_none_or(|b| !b.is_ascii_whitespace())
    {
        return Ok(None);
    }
    let t = after_const.trim_start();
    let tb = t.as_bytes();
    if tb.is_empty() || !is_ident_start(tb[0]) {
        return Ok(None);
    }
    let mut name_end = 1usize;
    while name_end < tb.len() && is_ident_continue(tb[name_end]) {
        name_end += 1;
    }
    let fn_name = t[..name_end].to_owned();
    let mut pos = src.len() - t.len() + name_end;
    let bytes = src.as_bytes();
    // Skip optional `: TxDef<...>` before `=`
    while pos < bytes.len() && bytes[pos] != b'=' && bytes[pos] != b';' && bytes[pos] != b'\n' {
        let np = skip_string_or_comment(src, pos)?;
        if np != pos {
            pos = np;
        } else {
            pos += 1;
        }
    }
    if pos >= bytes.len() || bytes[pos] != b'=' {
        return Ok(None);
    }
    pos += 1;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if !src[pos..].starts_with("defineTx") {
        return Ok(None);
    }
    let after_kw = pos + "defineTx".len();
    if bytes.get(after_kw).is_some_and(|&b| is_ident_continue(b)) {
        return Ok(None);
    }
    let mut q = after_kw;
    while q < bytes.len() && bytes[q].is_ascii_whitespace() {
        q += 1;
    }
    let mut generic_state_type = None;
    if q < bytes.len() && bytes[q] == b'<' {
        let close_g = find_matching_delim(src, q, b'<', b'>')?;
        let g_args = split_top_level_args(&src[q + 1..close_g])?;
        if let Some(first) = g_args.first() {
            generic_state_type = Some(first.clone());
        }
        q = close_g + 1;
        while q < bytes.len() && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
    }
    if q >= bytes.len() || bytes[q] != b'(' {
        return Ok(None);
    }
    let close_call = find_matching_delim(src, q, b'(', b')')?;
    let recipe_src = src[q + 1..close_call].trim().to_owned();
    let mut end_pos = close_call + 1;
    while end_pos < bytes.len() && (bytes[end_pos] == b' ' || bytes[end_pos] == b'\t') {
        end_pos += 1;
    }
    if end_pos < bytes.len() && bytes[end_pos] == b';' {
        end_pos += 1;
    }
    Ok(Some(DefineTxMatch {
        decl_start: start,
        decl_end: end_pos,
        is_exported,
        fn_name,
        generic_state_type,
        recipe_src,
    }))
}

fn lower_define_tx_decl(m: &DefineTxMatch, elm: &mut ElmRegistry) -> Result<String, String> {
    let parsed = parse_arrow_or_fn_recipe(&m.recipe_src, &m.fn_name)?;
    let first_param = parsed
        .params
        .first()
        .ok_or_else(|| format!("defineTx `{}` requires a draft state parameter", m.fn_name))?;

    let raw_state_ty = first_param
        .type_ann
        .as_deref()
        .or(m.generic_state_type.as_deref())
        .ok_or_else(|| {
            format!(
                "defineTx `{}` requires a state type annotation `(d: Draft<MyState>, ...) => ...` or `defineTx<MyState>(...)`",
                m.fn_name
            )
        })?;
    let state_type = unwrap_focus_or_draft_type(raw_state_ty)
        .unwrap_or(raw_state_ty)
        .to_owned();

    let mut has_fx = false;
    let mut runtime_param_types = Vec::new();
    let mut param_decls = Vec::new();
    param_decls.push(format!("{}: {state_type}", first_param.name));

    for (idx, p) in parsed.params[1..].iter().enumerate() {
        let is_last = idx + 2 == parsed.params.len();
        let is_fx = p.name == "fx" || p.type_ann.as_deref().is_some_and(|t| t.trim() == "Fx");
        if is_last && is_fx {
            has_fx = true;
            param_decls.push(format!("{}: Fx", p.name));
        } else {
            let pty = p.type_ann.clone().unwrap_or_else(|| "unknown".to_owned());
            runtime_param_types.push(pty.clone());
            if let Some(def) = &p.default_expr {
                param_decls.push(format!("{}: {pty} = {def}", p.name));
            } else {
                param_decls.push(format!("{}: {pty}", p.name));
            }
        }
    }

    let rewritten = rewrite_draft_recipe_body(&first_param.name, &state_type, &parsed.body)?;
    elm.named_txs.insert(
        m.fn_name.clone(),
        NamedTxMeta {
            fn_name: m.fn_name.clone(),
            state_type: state_type.clone(),
            runtime_param_types,
            has_fx,
            dirty_fields: rewritten.dirty_fields,
        },
    );

    let exp_prefix = if m.is_exported { "export " } else { "" };
    Ok(format!(
        "{exp_prefix}function {}({}): {state_type} {{\n{}\n}}",
        m.fn_name,
        param_decls.join(", "),
        rewritten.code
    ))
}

pub(super) struct ParsedRecipe {
    pub params: Vec<ParamSpec>,
    pub body: String,
}

pub(super) fn parse_arrow_or_fn_recipe(
    src: &str,
    context_label: &str,
) -> Result<ParsedRecipe, String> {
    let s = strip_outer_parens(src);
    if s.starts_with('(') {
        let close_p = find_matching_delim(s, 0, b'(', b')')?;
        let params = parse_param_spec_list(&s[1..close_p])?;
        let rest = &s[close_p + 1..];
        let arrow_pos = find_top_level_arrow(rest).ok_or_else(|| {
            format!("expected `=>` in transaction recipe in {context_label}, got: {src}")
        })?;
        let body = rest[arrow_pos + 2..].trim().to_owned();
        return Ok(ParsedRecipe { params, body });
    }
    // Single bare identifier param `d => ...`
    if let Some(arrow_pos) = find_top_level_arrow(s) {
        let lhs = s[..arrow_pos].trim();
        if is_valid_ident(lhs) {
            let params = parse_param_spec_list(lhs)?;
            let body = s[arrow_pos + 2..].trim().to_owned();
            return Ok(ParsedRecipe { params, body });
        }
    }
    Err(format!(
        "unsupported transaction recipe syntax in {context_label}: {src}"
    ))
}

fn find_top_level_arrow(src: &str) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut p = 0usize;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    while p + 1 < bytes.len() {
        if let Ok(next) = skip_string_or_comment(src, p)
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
            b'=' if par == 0 && br == 0 && bk == 0 && bytes[p + 1] == b'>' => return Some(p),
            _ => {}
        }
        p += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Draft Block -> Perceus FBIP Functional Rewriter
// ---------------------------------------------------------------------------

pub(super) struct RewrittenDraft {
    pub code: String,
    pub dirty_fields: Vec<String>,
}

#[derive(Clone, Debug)]
enum DraftOp {
    /// `d.<field> = rhs`
    RootField { field: String, rhs: String },
    /// `d.<sub_field>.<inner_field> = rhs`
    NestedField {
        sub_field: String,
        inner_field: String,
        rhs: String,
    },
    /// `d.<arr_field>[idx_expr] = rhs`
    ArraySetElem {
        arr_field: String,
        idx_expr: String,
        rhs: String,
    },
    /// `d.<arr_field>[idx_expr].<elem_field> = rhs`
    ArrayElemField {
        arr_field: String,
        idx_expr: String,
        elem_field: String,
        rhs: String,
    },
    /// Raw non-draft statement (with `d` reads rewritten to `__s`)
    RawStmt(String),
    /// Block control-flow `if (...) { ... } else { ... }` or `for (...) { ... }`
    ControlFlow(String),
    /// Early `return;` -> `return __s;` or `return expr;`
    ReturnStmt(Option<String>),
}

pub(super) fn rewrite_draft_recipe_body(
    draft_ident: &str,
    state_type: &str,
    raw_body: &str,
) -> Result<RewrittenDraft, String> {
    let trimmed = raw_body.trim();
    // Expression body (not `{ ... }` block): e.g. `d => ({ ...d, x: 1 })` or `d => d.count = d.count + 1`
    if !trimmed.starts_with('{') {
        let expr = strip_outer_parens(trimmed);
        if expr.starts_with('{') && expr.contains("...") {
            let dirty = extract_spread_override_keys(expr);
            return Ok(RewrittenDraft {
                code: format!("  return {expr};"),
                dirty_fields: dirty,
            });
        }
        // Single assignment expression `d.x = 1` or `d.x += 1`
        let synthetic_block = format!("{{ {trimmed}; }}");
        return rewrite_draft_recipe_body(draft_ident, state_type, &synthetic_block);
    }

    let close_brace = find_matching_delim(trimmed, 0, b'{', b'}')?;
    let inner = trimmed[1..close_brace].trim();
    if inner.is_empty() {
        return Ok(RewrittenDraft {
            code: format!("  return {draft_ident};"),
            dirty_fields: Vec::new(),
        });
    }

    let mut dirty_set = FxHashSet::default();
    let mut dirty_fields = Vec::new();
    let mut has_full_return = false;
    let ops = parse_draft_statements(
        inner,
        draft_ident,
        "__s",
        &mut dirty_set,
        &mut dirty_fields,
        &mut has_full_return,
    )?;
    if has_full_return {
        // A conditional or unconditional full-state `return expr` can replace any field,
        // so clear `dirty_fields` to trigger `ALL_PATHS_DIRTY`.
        dirty_fields.clear();
    }

    // Fast path: if every op is a simple non-conflicting RootField / NestedField / ArrayElemField
    // and there are no RawStmts, ControlFlow, or ReturnStmts, emit a single direct `return { ...d, ... };`!
    if let Some(single_ret) = try_emit_direct_single_spread(&ops, draft_ident) {
        return Ok(RewrittenDraft {
            code: format!("  return {single_ret};"),
            dirty_fields,
        });
    }

    let mut lines = Vec::new();
    lines.push(format!("  let __s: {state_type} = {draft_ident};"));
    emit_ops_onto_accum(&ops, "__s", "  ", &mut lines);
    if !matches!(ops.last(), Some(DraftOp::ReturnStmt(_))) {
        lines.push("  return __s;".to_owned());
    }
    Ok(RewrittenDraft {
        code: lines.join("\n"),
        dirty_fields,
    })
}

fn record_dirty(field: &str, set: &mut FxHashSet<String>, list: &mut Vec<String>) {
    if set.insert(field.to_owned()) {
        list.push(field.to_owned());
    }
}

fn extract_spread_override_keys(spread_obj: &str) -> Vec<String> {
    let inner = spread_obj
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(spread_obj);
    let Ok(parts) = split_top_level_args(inner) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for p in parts {
        let t = p.trim();
        if t.starts_with("...") {
            continue;
        }
        if let Some((k, _)) = t.split_once(':') {
            let k = k.trim();
            if is_valid_ident(k) {
                keys.push(k.to_owned());
            }
        } else if is_valid_ident(t) {
            keys.push(t.to_owned());
        }
    }
    keys
}

fn replace_ident_token(src: &str, from: &str, to: &str) -> String {
    if from == to {
        return src.to_owned();
    }
    let Ok(tokens) = tokenize_ui(src) else {
        return src.to_owned();
    };
    let mut out = String::with_capacity(src.len() + 16);
    let mut cursor = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != UiTokKind::Ident || tok.text(src) != from {
            continue;
        }
        let prev_kind = i.checked_sub(1).map(|p| tokens[p].kind);
        let next_kind = tokens.get(i + 1).map(|n| n.kind);
        let is_member_prop = matches!(
            prev_kind,
            Some(UiTokKind::Punct(
                Punctuator::Dot | Punctuator::OptionalChain
            ))
        );
        let is_obj_key = matches!(
            prev_kind,
            Some(UiTokKind::Punct(Punctuator::LeftBrace | Punctuator::Comma))
        ) && matches!(next_kind, Some(UiTokKind::Punct(Punctuator::Colon)));
        if !is_member_prop && !is_obj_key {
            let is_shorthand_prop = matches!(
                prev_kind,
                Some(UiTokKind::Punct(Punctuator::LeftBrace | Punctuator::Comma))
            ) && matches!(
                next_kind,
                Some(UiTokKind::Punct(Punctuator::Comma | Punctuator::RightBrace))
            );
            if tok.start > cursor {
                out.push_str(&src[cursor..tok.start]);
            }
            if is_shorthand_prop {
                out.push_str(from);
                out.push_str(": ");
                out.push_str(to);
            } else {
                out.push_str(to);
            }
            cursor = tok.end;
        }
    }
    if cursor < src.len() {
        out.push_str(&src[cursor..]);
    }
    out
}

/// Strips leading whitespace and JS comments (`//...`, `/*...*/`) from a statement slice.
fn strip_leading_ws_and_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with("//") {
            if let Some(nl) = s.find('\n') {
                s = &s[nl + 1..];
                continue;
            }
            return "";
        }
        if s.starts_with("/*") {
            if let Some(end) = s[2..].find("*/") {
                s = &s[2 + end + 2..];
                continue;
            }
            return "";
        }
        return s;
    }
}

fn split_block_statements(block_inner: &str) -> Result<Vec<String>, String> {
    let tokens = tokenize_ui(block_inner)?;
    let mut raw_stmts: Vec<String> = Vec::new();
    let mut start_byte = 0usize;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;

    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i];

        // Automatic Semicolon Insertion (ASI) between top-level statements separated by a newline
        if par == 0
            && br == 0
            && bk == 0
            && tok.line_terminator_before
            && i > 0
            && tokens[i - 1].end > start_byte
        {
            let prev = tokens[i - 1];
            let prev_ends_stmt = matches!(
                prev.kind,
                UiTokKind::Ident
                    | UiTokKind::Number
                    | UiTokKind::String
                    | UiTokKind::RegExp
                    | UiTokKind::TemplateNoSub
                    | UiTokKind::TemplateTail
                    | UiTokKind::Punct(
                        Punctuator::RightParen
                            | Punctuator::RightBracket
                            | Punctuator::RightBrace
                            | Punctuator::Increment
                            | Punctuator::Decrement
                    )
                    | UiTokKind::Keyword(
                        crate::engine::compiler::lexer::Keyword::True
                            | crate::engine::compiler::lexer::Keyword::False
                            | crate::engine::compiler::lexer::Keyword::Null
                            | crate::engine::compiler::lexer::Keyword::This
                            | crate::engine::compiler::lexer::Keyword::Return
                    )
            );
            let next_continues_expr = matches!(
                tok.kind,
                UiTokKind::Punct(
                    Punctuator::Dot
                        | Punctuator::OptionalChain
                        | Punctuator::Question
                        | Punctuator::Colon
                        | Punctuator::Comma
                        | Punctuator::LogicalAnd
                        | Punctuator::LogicalOr
                        | Punctuator::NullishCoalesce
                        | Punctuator::Equal
                        | Punctuator::EqualEqual
                        | Punctuator::StrictEqual
                        | Punctuator::NotEqual
                        | Punctuator::StrictNotEqual
                        | Punctuator::Less
                        | Punctuator::LessEqual
                        | Punctuator::Greater
                        | Punctuator::GreaterEqual
                        | Punctuator::Plus
                        | Punctuator::Minus
                        | Punctuator::Multiply
                        | Punctuator::Divide
                        | Punctuator::Remainder
                        | Punctuator::BitOr
                        | Punctuator::BitAnd
                        | Punctuator::BitXor
                        | Punctuator::Arrow
                        | Punctuator::Semicolon
                ) | UiTokKind::Keyword(crate::engine::compiler::lexer::Keyword::Else)
            );
            if prev_ends_stmt && !next_continues_expr {
                let seg = strip_leading_ws_and_comments(&block_inner[start_byte..prev.end]).trim();
                if !seg.is_empty() {
                    raw_stmts.push(seg.to_owned());
                }
                start_byte = tok.start;
            }
        }

        match tok.kind {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => par = (par - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => bk = (bk - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => {
                br = (br - 1).max(0);
                if par == 0 && br == 0 && bk == 0 {
                    let next_is_else = tokens.get(i + 1).is_some_and(|nt| {
                        nt.kind == UiTokKind::Keyword(crate::engine::compiler::lexer::Keyword::Else)
                    });
                    if !next_is_else {
                        let seg =
                            strip_leading_ws_and_comments(&block_inner[start_byte..tok.end]).trim();
                        if seg.starts_with("if")
                            || seg.starts_with("for")
                            || seg.starts_with("while")
                        {
                            raw_stmts.push(seg.to_owned());
                            start_byte = tok.end;
                        }
                    }
                }
            }
            UiTokKind::Punct(Punctuator::Semicolon) if par == 0 && br == 0 && bk == 0 => {
                let seg = strip_leading_ws_and_comments(&block_inner[start_byte..tok.start]).trim();
                if !seg.is_empty() {
                    raw_stmts.push(seg.to_owned());
                }
                start_byte = tok.end;
            }
            _ => {}
        }
        i += 1;
    }

    let tail = strip_leading_ws_and_comments(&block_inner[start_byte..]).trim();
    if !tail.is_empty() {
        raw_stmts.push(tail.to_owned());
    }

    // Re-attach single-statement `if (...) stmt; else ...` where `;` split `else` into the next item.
    let mut stmts: Vec<String> = Vec::with_capacity(raw_stmts.len());
    for seg in raw_stmts {
        if seg.starts_with("else")
            && seg.as_bytes().get(4).is_none_or(|&b| !is_ident_continue(b))
            && let Some(prev) = stmts.last_mut()
            && prev.starts_with("if")
        {
            prev.push_str("; ");
            prev.push_str(&seg);
        } else {
            stmts.push(seg);
        }
    }

    Ok(stmts)
}

fn parse_draft_statements(
    block_inner: &str,
    draft_ident: &str,
    accum_var: &str,
    dirty_set: &mut FxHashSet<String>,
    dirty_fields: &mut Vec<String>,
    has_full_return: &mut bool,
) -> Result<Vec<DraftOp>, String> {
    let raw_stmts = split_block_statements(block_inner)?;
    let mut ops = Vec::with_capacity(raw_stmts.len());

    for raw in raw_stmts {
        let stmt = strip_leading_ws_and_comments(&raw).trim();
        if stmt.is_empty() {
            continue;
        }
        // Control flow: `if (...) { ... } [else ...]`
        if stmt.starts_with("if")
            && stmt
                .as_bytes()
                .get(2)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
        {
            let rewritten_cf = rewrite_if_chain(
                stmt,
                draft_ident,
                accum_var,
                dirty_set,
                dirty_fields,
                has_full_return,
            )?;
            ops.push(DraftOp::ControlFlow(rewritten_cf));
            continue;
        }
        // Control flow: `for (...) { ... }` or `while (...) { ... }`
        for kw in ["for", "while"] {
            if stmt.starts_with(kw)
                && stmt
                    .as_bytes()
                    .get(kw.len())
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
            {
                let open_p = stmt
                    .find('(')
                    .ok_or_else(|| format!("malformed `{kw}` in $tx"))?;
                let close_p = find_matching_delim(stmt, open_p, b'(', b')')?;
                let header = replace_ident_token(&stmt[..=close_p], draft_ident, accum_var);
                let body_part = stmt[close_p + 1..].trim();
                let inner_body = if body_part.starts_with('{') {
                    let cb = find_matching_delim(body_part, 0, b'{', b'}')?;
                    &body_part[1..cb]
                } else {
                    body_part
                };
                let sub_ops = parse_draft_statements(
                    inner_body,
                    draft_ident,
                    accum_var,
                    dirty_set,
                    dirty_fields,
                    has_full_return,
                )?;
                let mut body_lines = Vec::new();
                emit_ops_onto_accum(&sub_ops, accum_var, "    ", &mut body_lines);
                ops.push(DraftOp::ControlFlow(format!(
                    "{header} {{\n{}\n  }}",
                    body_lines.join("\n")
                )));
                break;
            }
        }
        if matches!(ops.last(), Some(DraftOp::ControlFlow(_)))
            && (stmt.starts_with("for") || stmt.starts_with("while"))
        {
            continue;
        }

        // `return` or `return expr`
        if stmt == "return"
            || (stmt.starts_with("return")
                && stmt
                    .as_bytes()
                    .get(6)
                    .is_some_and(|b| b.is_ascii_whitespace()))
        {
            let arg = stmt["return".len()..].trim();
            if arg.is_empty() || arg == draft_ident {
                ops.push(DraftOp::ReturnStmt(None));
            } else {
                *has_full_return = true;
                ops.push(DraftOp::ReturnStmt(Some(replace_ident_token(
                    arg,
                    draft_ident,
                    accum_var,
                ))));
            }
            continue;
        }

        // Array mutator calls on `d.<arr>.push(...)` / `pop()` / `splice(...)`
        if let Some(arr_op) =
            try_parse_draft_array_method(stmt, draft_ident, accum_var, dirty_set, dirty_fields)?
        {
            ops.push(arr_op);
            continue;
        }

        // Draft property/element assignment (`d.x = ...`, `d.x += ...`, `d.x++`, `++d.x`, `d.a.b = ...`, `d.arr[i].k = ...`)
        if let Some(assign_op) =
            try_parse_draft_assignment(stmt, draft_ident, accum_var, dirty_set, dirty_fields)?
        {
            ops.push(assign_op);
            continue;
        }

        ops.push(DraftOp::RawStmt(format!(
            "{};",
            replace_ident_token(stmt, draft_ident, accum_var)
        )));
    }

    Ok(ops)
}

fn rewrite_if_chain(
    stmt: &str,
    draft_ident: &str,
    accum_var: &str,
    dirty_set: &mut FxHashSet<String>,
    dirty_fields: &mut Vec<String>,
    has_full_return: &mut bool,
) -> Result<String, String> {
    let open_p = stmt
        .find('(')
        .ok_or_else(|| "expected `(` after `if`".to_owned())?;
    let close_p = find_matching_delim(stmt, open_p, b'(', b')')?;
    let cond = replace_ident_token(&stmt[open_p + 1..close_p], draft_ident, accum_var);
    let after_cond = stmt[close_p + 1..].trim();

    let (then_inner, rest_after_then) = if after_cond.starts_with('{') {
        let cb = find_matching_delim(after_cond, 0, b'{', b'}')?;
        (&after_cond[1..cb], after_cond[cb + 1..].trim())
    } else if let Some((before_else, after_else)) = split_single_stmt_if_else(after_cond)? {
        (before_else, after_else)
    } else {
        (after_cond, "")
    };

    let then_ops = parse_draft_statements(
        then_inner,
        draft_ident,
        accum_var,
        dirty_set,
        dirty_fields,
        has_full_return,
    )?;
    let mut then_lines = Vec::new();
    emit_ops_onto_accum(&then_ops, accum_var, "    ", &mut then_lines);

    let mut out = format!("if ({cond}) {{\n{}\n  }}", then_lines.join("\n"));
    if let Some(after_else) = rest_after_then.strip_prefix("else") {
        let else_body = after_else.trim();
        if else_body.starts_with("if")
            && else_body
                .as_bytes()
                .get(2)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
        {
            let nested = rewrite_if_chain(
                else_body,
                draft_ident,
                accum_var,
                dirty_set,
                dirty_fields,
                has_full_return,
            )?;
            out.push_str(" else ");
            out.push_str(&nested);
        } else {
            let else_inner = if else_body.starts_with('{') {
                let cb = find_matching_delim(else_body, 0, b'{', b'}')?;
                &else_body[1..cb]
            } else {
                else_body
            };
            let else_ops = parse_draft_statements(
                else_inner,
                draft_ident,
                accum_var,
                dirty_set,
                dirty_fields,
                has_full_return,
            )?;
            let mut else_lines = Vec::new();
            emit_ops_onto_accum(&else_ops, accum_var, "    ", &mut else_lines);
            out.push_str(&format!(" else {{\n{}\n  }}", else_lines.join("\n")));
        }
    }
    Ok(out)
}

fn split_single_stmt_if_else(after_cond: &str) -> Result<Option<(&str, &str)>, String> {
    let tokens = tokenize_ui(after_cond)?;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    for tok in tokens {
        match tok.kind {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => par = (par - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => br = (br - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => bk = (bk - 1).max(0),
            UiTokKind::Keyword(crate::engine::compiler::lexer::Keyword::Else)
                if par == 0 && br == 0 && bk == 0 =>
            {
                let before = after_cond[..tok.start].trim().trim_end_matches(';').trim();
                return Ok(Some((before, &after_cond[tok.start..])));
            }
            _ => {}
        }
    }
    Ok(None)
}

fn try_parse_draft_array_method(
    stmt: &str,
    draft_ident: &str,
    accum_var: &str,
    dirty_set: &mut FxHashSet<String>,
    dirty_fields: &mut Vec<String>,
) -> Result<Option<DraftOp>, String> {
    let prefix = format!("{draft_ident}.");
    let Some(after_d) = stmt.strip_prefix(&prefix) else {
        return Ok(None);
    };
    let Some(open_p) = after_d.find('(') else {
        return Ok(None);
    };
    let close_p = find_matching_delim(after_d, open_p, b'(', b')')?;
    if close_p != after_d.len() - 1 {
        return Ok(None);
    }
    let callee = after_d[..open_p].trim();
    let args_raw = &after_d[open_p + 1..close_p];
    let Some((path_str, method)) = callee.rsplit_once('.') else {
        return Ok(None);
    };
    if !matches!(method, "push" | "pop" | "splice") {
        return Ok(None);
    }
    let args: Vec<String> = split_top_level_args(args_raw)?
        .into_iter()
        .map(|a| replace_ident_token(&a, draft_ident, accum_var))
        .collect();

    let helper_call = |arr_expr: &str| -> Result<String, String> {
        match method {
            "push" => {
                if args.len() != 1 {
                    return Err("draft array `.push(...)` expects 1 argument".to_owned());
                }
                Ok(format!("txArrayPush({arr_expr}, {})", args[0]))
            }
            "pop" => Ok(format!("txArrayPop({arr_expr})")),
            "splice" => {
                if args.is_empty() {
                    return Err("draft array `.splice(...)` requires start index".to_owned());
                }
                let del_part = if args.len() >= 2 {
                    args[1..].join(", ")
                } else {
                    format!("{arr_expr}.length - ({})", args[0])
                };
                Ok(format!(
                    "txArraySplice({arr_expr}, {}, {del_part})",
                    args[0]
                ))
            }
            _ => unreachable!(),
        }
    };

    if is_valid_ident(path_str) {
        record_dirty(path_str, dirty_set, dirty_fields);
        let rhs = helper_call(&format!("{accum_var}.{path_str}"))?;
        return Ok(Some(DraftOp::RootField {
            field: path_str.to_owned(),
            rhs,
        }));
    }
    if let Some((sub, inner)) = path_str.split_once('.')
        && is_valid_ident(sub)
        && is_valid_ident(inner)
    {
        record_dirty(sub, dirty_set, dirty_fields);
        let rhs = helper_call(&format!("{accum_var}.{sub}.{inner}"))?;
        return Ok(Some(DraftOp::NestedField {
            sub_field: sub.to_owned(),
            inner_field: inner.to_owned(),
            rhs,
        }));
    }
    Ok(None)
}

fn try_parse_draft_assignment(
    stmt: &str,
    draft_ident: &str,
    accum_var: &str,
    dirty_set: &mut FxHashSet<String>,
    dirty_fields: &mut Vec<String>,
) -> Result<Option<DraftOp>, String> {
    let prefix = format!("{draft_ident}.");
    // Handle prefix `++d.x` / `--d.x` and suffix `d.x++` / `d.x--`
    if let Some(inc_lhs) = stmt.strip_prefix("++").or_else(|| stmt.strip_suffix("++")) {
        let lhs = inc_lhs.trim();
        if lhs.starts_with(&prefix) {
            let expanded = format!("{lhs} = {lhs} + 1");
            return try_parse_draft_assignment(
                &expanded,
                draft_ident,
                accum_var,
                dirty_set,
                dirty_fields,
            );
        }
    }
    if let Some(dec_lhs) = stmt.strip_prefix("--").or_else(|| stmt.strip_suffix("--")) {
        let lhs = dec_lhs.trim();
        if lhs.starts_with(&prefix) {
            let expanded = format!("{lhs} = {lhs} - 1");
            return try_parse_draft_assignment(
                &expanded,
                draft_ident,
                accum_var,
                dirty_set,
                dirty_fields,
            );
        }
    }
    if !stmt.starts_with(&prefix) {
        return Ok(None);
    }

    // Find top-level assignment operator via formal token stream
    let tokens = tokenize_ui(stmt)?;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut assign_found: Option<(usize, usize, Option<&str>)> = None;

    for tok in tokens {
        match tok.kind {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => par = (par - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => br = (br - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => bk = (bk - 1).max(0),
            UiTokKind::Punct(p) if par == 0 && br == 0 && bk == 0 => {
                let compound = match p {
                    Punctuator::Equal => Some(None),
                    Punctuator::PlusAssign => Some(Some("+")),
                    Punctuator::MinusAssign => Some(Some("-")),
                    Punctuator::MultiplyAssign => Some(Some("*")),
                    Punctuator::DivideAssign => Some(Some("/")),
                    Punctuator::RemainderAssign => Some(Some("%")),
                    Punctuator::ExponentAssign => Some(Some("**")),
                    Punctuator::ShiftLeftAssign => Some(Some("<<")),
                    Punctuator::ShiftRightAssign => Some(Some(">>")),
                    Punctuator::UnsignedShiftRightAssign => Some(Some(">>>")),
                    Punctuator::BitAndAssign => Some(Some("&")),
                    Punctuator::BitOrAssign => Some(Some("|")),
                    Punctuator::BitXorAssign => Some(Some("^")),
                    Punctuator::LogicalAndAssign => Some(Some("&&")),
                    Punctuator::LogicalOrAssign => Some(Some("||")),
                    Punctuator::NullishAssign => Some(Some("??")),
                    _ => None,
                };
                if let Some(op) = compound {
                    assign_found = Some((tok.start, tok.end, op));
                    break;
                }
            }
            _ => {}
        }
    }

    let Some((op_start, op_end, compound)) = assign_found else {
        return Ok(None);
    };
    let lhs_raw = stmt[..op_start].trim();
    let rhs_raw = stmt[op_end..].trim();
    let lhs_rewritten = replace_ident_token(lhs_raw, draft_ident, accum_var);
    let rhs_rewritten = replace_ident_token(rhs_raw, draft_ident, accum_var);
    let rhs = if let Some(bin_op) = compound {
        format!("({lhs_rewritten}) {bin_op} ({rhs_rewritten})")
    } else {
        rhs_rewritten
    };

    let path = lhs_raw.strip_prefix(&prefix).unwrap().trim();
    // 1. `d.<field>`
    if is_valid_ident(path) {
        record_dirty(path, dirty_set, dirty_fields);
        return Ok(Some(DraftOp::RootField {
            field: path.to_owned(),
            rhs,
        }));
    }
    // 2. `d.<arr_field>[idx]` or `d.<arr_field>[idx].<elem_field>`
    if let Some(open_bk) = path.find('[') {
        let arr_field = path[..open_bk].trim();
        if is_valid_ident(arr_field) {
            let close_bk = find_matching_delim(path, open_bk, b'[', b']')?;
            let idx_raw = &path[open_bk + 1..close_bk];
            let idx_expr = replace_ident_token(idx_raw.trim(), draft_ident, accum_var);
            let after_bk = path[close_bk + 1..].trim();
            if after_bk.is_empty() {
                record_dirty(arr_field, dirty_set, dirty_fields);
                return Ok(Some(DraftOp::ArraySetElem {
                    arr_field: arr_field.to_owned(),
                    idx_expr,
                    rhs,
                }));
            }
            if let Some(elem_field) = after_bk.strip_prefix('.')
                && is_valid_ident(elem_field.trim())
            {
                record_dirty(arr_field, dirty_set, dirty_fields);
                return Ok(Some(DraftOp::ArrayElemField {
                    arr_field: arr_field.to_owned(),
                    idx_expr,
                    elem_field: elem_field.trim().to_owned(),
                    rhs,
                }));
            }
        }
    }
    // 3. `d.<sub_field>.<inner_field>`
    if let Some((sub, inner)) = path.split_once('.')
        && is_valid_ident(sub.trim())
        && is_valid_ident(inner.trim())
    {
        record_dirty(sub.trim(), dirty_set, dirty_fields);
        return Ok(Some(DraftOp::NestedField {
            sub_field: sub.trim().to_owned(),
            inner_field: inner.trim().to_owned(),
            rhs,
        }));
    }

    Err(format!(
        "unsupported deep draft assignment `{lhs_raw}` in $tx (extract a focused `$tx($focus(...))` or `defineTx` for >2 levels)"
    ))
}

/// Returns `true` if `expr` reads any mutated root field on `accum_var`, OR passes/indexes
/// `accum_var` in a way that could observe any mutated field (e.g. `sumState(__s)` or `__s["k"]`).
fn expr_reads_mutated_root(expr: &str, accum_var: &str, mutated_roots: &FxHashSet<String>) -> bool {
    if mutated_roots.is_empty() {
        return false;
    }
    let Ok(tokens) = tokenize_ui(expr) else {
        return true;
    };
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != UiTokKind::Ident || tok.text(expr) != accum_var {
            continue;
        }
        let prev_is_dot = i.checked_sub(1).is_some_and(|p| {
            matches!(
                tokens[p].kind,
                UiTokKind::Punct(Punctuator::Dot | Punctuator::OptionalChain)
            )
        });
        if prev_is_dot {
            continue;
        }
        if let Some(dot) = tokens.get(i + 1)
            && dot.is_punct(Punctuator::Dot)
            && let Some(prop) = tokens.get(i + 2)
            && prop.is_ident_or_kw()
        {
            if mutated_roots.contains(prop.text(expr)) {
                return true;
            }
            continue;
        }
        return true;
    }
    false
}

fn try_emit_direct_single_spread(ops: &[DraftOp], draft_ident: &str) -> Option<String> {
    if ops.is_empty() {
        return Some(draft_ident.to_owned());
    }
    // Only coalesce into a single direct return if no op reads an earlier mutated field or bare `__s`
    type FieldOverrides = Vec<(String, String)>;
    let mut mutated_roots = FxHashSet::default();
    let mut root_overrides: FieldOverrides = Vec::new();
    let mut nested_overrides: Vec<(String, FieldOverrides)> = Vec::new();
    let mut array_elem_overrides: Vec<(String, String, FieldOverrides)> = Vec::new();

    for op in ops {
        match op {
            DraftOp::RootField { field, rhs } => {
                if expr_reads_mutated_root(rhs, "__s", &mutated_roots) {
                    return None;
                }
                if mutated_roots.contains(field) {
                    return None;
                }
                mutated_roots.insert(field.clone());
                let clean_rhs = replace_ident_token(rhs, "__s", draft_ident);
                root_overrides.push((field.clone(), clean_rhs));
            }
            DraftOp::NestedField {
                sub_field,
                inner_field,
                rhs,
            } => {
                if expr_reads_mutated_root(rhs, "__s", &mutated_roots) {
                    return None;
                }
                let clean_rhs = replace_ident_token(rhs, "__s", draft_ident);
                if let Some((_, list)) = nested_overrides.iter_mut().find(|(sf, _)| sf == sub_field)
                {
                    if list.iter().any(|(inf, _)| inf == inner_field) {
                        return None;
                    }
                    list.push((inner_field.clone(), clean_rhs));
                } else {
                    if mutated_roots.contains(sub_field) {
                        return None;
                    }
                    mutated_roots.insert(sub_field.clone());
                    nested_overrides
                        .push((sub_field.clone(), vec![(inner_field.clone(), clean_rhs)]));
                }
            }
            DraftOp::ArrayElemField {
                arr_field,
                idx_expr,
                elem_field,
                rhs,
            } => {
                if expr_reads_mutated_root(rhs, "__s", &mutated_roots)
                    || expr_reads_mutated_root(idx_expr, "__s", &mutated_roots)
                {
                    return None;
                }
                let clean_idx = replace_ident_token(idx_expr, "__s", draft_ident);
                let clean_rhs = replace_ident_token(rhs, "__s", draft_ident);
                if let Some((_, existing_idx, list)) = array_elem_overrides
                    .iter_mut()
                    .find(|(af, _, _)| af == arr_field)
                {
                    if existing_idx != &clean_idx || list.iter().any(|(ef, _)| ef == elem_field) {
                        return None;
                    }
                    list.push((elem_field.clone(), clean_rhs));
                } else {
                    if mutated_roots.contains(arr_field) {
                        return None;
                    }
                    mutated_roots.insert(arr_field.clone());
                    array_elem_overrides.push((
                        arr_field.clone(),
                        clean_idx,
                        vec![(elem_field.clone(), clean_rhs)],
                    ));
                }
            }
            DraftOp::ArraySetElem {
                arr_field,
                idx_expr,
                rhs,
            } => {
                if expr_reads_mutated_root(rhs, "__s", &mutated_roots)
                    || expr_reads_mutated_root(idx_expr, "__s", &mutated_roots)
                    || mutated_roots.contains(arr_field)
                {
                    return None;
                }
                mutated_roots.insert(arr_field.clone());
                let clean_idx = replace_ident_token(idx_expr, "__s", draft_ident);
                let clean_rhs = replace_ident_token(rhs, "__s", draft_ident);
                root_overrides.push((
                    arr_field.clone(),
                    format!("{draft_ident}.{arr_field}.with({clean_idx}, {clean_rhs})"),
                ));
            }
            DraftOp::RawStmt(_) | DraftOp::ControlFlow(_) | DraftOp::ReturnStmt(_) => return None,
        }
    }

    let mut fields_code = vec![format!("...{draft_ident}")];
    for (k, v) in root_overrides {
        fields_code.push(format!("{k}: {v}"));
    }
    for (sf, pairs) in nested_overrides {
        let inner: Vec<String> = std::iter::once(format!("...{draft_ident}.{sf}"))
            .chain(pairs.into_iter().map(|(ik, iv)| format!("{ik}: {iv}")))
            .collect();
        fields_code.push(format!("{sf}: {{ {} }}", inner.join(", ")));
    }
    for (af, idx_c, pairs) in array_elem_overrides {
        let inner: Vec<String> = std::iter::once(format!("...{draft_ident}.{af}[{idx_c}]"))
            .chain(pairs.into_iter().map(|(ek, ev)| format!("{ek}: {ev}")))
            .collect();
        fields_code.push(format!(
            "{af}: {draft_ident}.{af}.with({idx_c}, {{ {} }})",
            inner.join(", ")
        ));
    }
    Some(format!("{{ {} }}", fields_code.join(", ")))
}

fn emit_ops_onto_accum(ops: &[DraftOp], accum_var: &str, indent: &str, out: &mut Vec<String>) {
    let mut i = 0usize;
    while i < ops.len() {
        // Coalesce consecutive RootField ops that don't read an earlier field in the same batch
        if matches!(ops[i], DraftOp::RootField { .. }) {
            let mut batch_fields = FxHashSet::default();
            let mut pairs = Vec::new();
            while i < ops.len() {
                if let DraftOp::RootField { field, rhs } = &ops[i] {
                    if batch_fields.contains(field)
                        || expr_reads_mutated_root(rhs, accum_var, &batch_fields)
                    {
                        break;
                    }
                    batch_fields.insert(field.clone());
                    pairs.push(format!("{field}: {rhs}"));
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(format!(
                "{indent}{accum_var} = {{ ...{accum_var}, {} }};",
                pairs.join(", ")
            ));
            continue;
        }
        // Coalesce consecutive NestedField ops on the same `sub_field`
        if let DraftOp::NestedField { sub_field, .. } = &ops[i] {
            let target_sub = sub_field.clone();
            let mut seen_inner = FxHashSet::default();
            let mut pairs = Vec::new();
            while i < ops.len() {
                if let DraftOp::NestedField {
                    sub_field: sf,
                    inner_field,
                    rhs,
                } = &ops[i]
                    && sf == &target_sub
                    && !seen_inner.contains(inner_field)
                    && !seen_inner
                        .iter()
                        .any(|inf| rhs.contains(&format!("{accum_var}.{target_sub}.{inf}")))
                {
                    seen_inner.insert(inner_field.clone());
                    pairs.push(format!("{inner_field}: {rhs}"));
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(format!(
                "{indent}{accum_var} = {{ ...{accum_var}, {target_sub}: {{ ...{accum_var}.{target_sub}, {} }} }};",
                pairs.join(", ")
            ));
            continue;
        }
        // Coalesce consecutive ArrayElemField ops on the same `(arr_field, idx_expr)`
        if let DraftOp::ArrayElemField {
            arr_field,
            idx_expr,
            ..
        } = &ops[i]
        {
            let target_af = arr_field.clone();
            let target_idx = idx_expr.clone();
            let mut seen_ef = FxHashSet::default();
            let mut pairs = Vec::new();
            while i < ops.len() {
                if let DraftOp::ArrayElemField {
                    arr_field: af,
                    idx_expr: ix,
                    elem_field,
                    rhs,
                } = &ops[i]
                    && af == &target_af
                    && ix == &target_idx
                    && !seen_ef.contains(elem_field)
                    && !seen_ef.iter().any(|ef| rhs.contains(&format!("].{ef}")))
                {
                    seen_ef.insert(elem_field.clone());
                    pairs.push(format!("{elem_field}: {rhs}"));
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(format!(
                "{indent}{accum_var} = {{ ...{accum_var}, {target_af}: {accum_var}.{target_af}.with({target_idx}, {{ ...{accum_var}.{target_af}[{target_idx}], {} }}) }};",
                pairs.join(", ")
            ));
            continue;
        }

        match &ops[i] {
            DraftOp::ArraySetElem {
                arr_field,
                idx_expr,
                rhs,
            } => {
                out.push(format!(
                    "{indent}{accum_var} = {{ ...{accum_var}, {arr_field}: {accum_var}.{arr_field}.with({idx_expr}, {rhs}) }};"
                ));
            }
            DraftOp::RawStmt(s) => {
                out.push(format!("{indent}{s}"));
            }
            DraftOp::ControlFlow(cf) => {
                out.push(format!("{indent}{cf}"));
            }
            DraftOp::ReturnStmt(None) => {
                out.push(format!("{indent}return {accum_var};"));
            }
            DraftOp::ReturnStmt(Some(expr)) => {
                out.push(format!("{indent}return {expr};"));
            }
            _ => unreachable!(),
        }
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// `$tx` / `bindTx` / `$focus` Expression Lowering & Stepper Synthesis
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) struct ScopeFocusBinding {
    pub state_type: String,
    /// `0` when inherited dynamically from component `__inst` (`instLensTag`), `> 0` when fixed at call site.
    pub fixed_lens_tag: i32,
    /// Optional row index expression when bound inside `<For each={$focus(...)}>`.
    pub row_index_ident: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct LoweredEventTx {
    pub handler_const: String,
    pub captured_exprs: Vec<String>,
    pub row_index_ident: Option<String>,
}

/// Parses `$focus(inner)` and returns `Some(inner_trimmed)` if `expr` is a `$focus(...)` call.
pub(super) fn try_unwrap_focus_call(expr: &str) -> Result<Option<String>, String> {
    let s = strip_outer_parens(expr);
    let Some(rest) = s.strip_prefix("$focus") else {
        return Ok(None);
    };
    let rest = rest.trim_start();
    let after_gen = if rest.starts_with('<') {
        let cg = find_matching_delim(rest, 0, b'<', b'>')?;
        rest[cg + 1..].trim_start()
    } else {
        rest
    };
    if !after_gen.starts_with('(') {
        return Ok(None);
    }
    let close_p = find_matching_delim(after_gen, 0, b'(', b')')?;
    if close_p != after_gen.len() - 1 {
        return Ok(None);
    }
    Ok(Some(after_gen[1..close_p].trim().to_owned()))
}

/// Resolves a `$focus(base.field)` expression against known scope bindings, registering its
/// `LensInstanceDef` in `elm` and returning `(unwrapped_value_expr, lens_tag)`.
pub(super) fn resolve_focus_arg_expr(
    raw_expr: &str,
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
) -> Result<(String, Option<i32>), String> {
    let Some(inner) = try_unwrap_focus_call(raw_expr)? else {
        return Ok((erase_inline_focus_calls(raw_expr)?, None));
    };
    // Check `rootIdent.field`
    if let Some((base_id, field)) = inner.split_once('.')
        && is_valid_ident(base_id.trim())
        && is_valid_ident(field.trim())
        && let Some(base_focus) = focus_scope.get(base_id.trim())
        && let Some(raw_field_ty) = elm.lookup_field_type(&base_focus.state_type, field.trim())
    {
        let slice_type = unwrap_focus_or_draft_type(&raw_field_ty)
            .unwrap_or(&raw_field_ty)
            .to_owned();
        let tag = elm.register_lens(LensPathKind::Field {
            root_type: base_focus.state_type.clone(),
            field_name: field.trim().to_owned(),
            slice_type,
        });
        return Ok((inner, Some(tag)));
    }
    Ok((inner, None))
}

/// Erases any remaining `$focus(x)` wrappers to `(x)` inside general expressions.
pub(super) fn erase_inline_focus_calls(src: &str) -> Result<String, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut last = 0usize;
    let mut p = 0usize;
    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        if src[p..].starts_with("$focus") {
            let prev = if p > 0 { bytes[p - 1] } else { 0 };
            let after = p + "$focus".len();
            if !is_ident_continue(prev) && bytes.get(after).is_none_or(|&b| !is_ident_continue(b)) {
                let mut q = after;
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
                    out.push_str(&src[last..p]);
                    let inner = erase_inline_focus_calls(src[q + 1..close_p].trim())?;
                    out.push_str(&inner);
                    last = close_p + 1;
                    p = close_p + 1;
                    continue;
                }
            }
        }
        let c = src[p..].chars().next().unwrap();
        p += c.len_utf8();
    }
    out.push_str(&src[last..]);
    Ok(out)
}

/// Attempts to lower a JSX event expression (`$tx(...)` or `bindTx(...)`) into a zero-closure
/// static handler + `CaptureBank` slot list!
pub(super) fn try_lower_jsx_event_tx(
    expr_raw: &str,
    expected_ev_arity: usize,
    dynamic_scope_vars: &[(&str, &str)], // (ident, ts_type)
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
    extra_decls: &mut Vec<String>,
    fn_name: &str,
) -> Result<Option<LoweredEventTx>, String> {
    let s = strip_outer_parens(expr_raw);
    let compiled = if s.starts_with("$tx")
        && s.as_bytes().get(3).is_none_or(|&b| !is_ident_continue(b))
    {
        Some(compile_inline_tx_call(
            s,
            expected_ev_arity,
            dynamic_scope_vars,
            focus_scope,
            elm,
            extra_decls,
            fn_name,
        )?)
    } else if s.starts_with("bindTx") && s.as_bytes().get(6).is_none_or(|&b| !is_ident_continue(b))
    {
        Some(compile_bind_tx_call(
            s,
            expected_ev_arity,
            focus_scope,
            elm,
            fn_name,
        )?)
    } else {
        None
    };

    let Some(spec) = compiled else {
        return Ok(None);
    };
    if spec.captured_exprs.len() + expected_ev_arity > 3 {
        return Err(format!(
            "$tx in {fn_name} captures {} values + {expected_ev_arity} event args (max 3 total queued slots)",
            spec.captured_exprs.len()
        ));
    }

    let hid_idx = elm.handler_counter;
    elm.handler_counter += 1;
    let hid_const = format!("__HID_{fn_name}_{hid_idx}");
    let hfn_name = format!("__hfn_{fn_name}_{hid_idx}");

    let dyn_names: Vec<String> = dynamic_scope_vars
        .iter()
        .map(|&(n, _)| n.to_owned())
        .collect();
    let mut dyn_captured_exprs = Vec::new();
    let mut q_args = Vec::new();
    for cap_expr in spec.captured_exprs {
        if collect_referenced_candidates(&cap_expr, &dyn_names).is_empty() {
            q_args.push(cap_expr);
        } else {
            let slot_idx = dyn_captured_exprs.len();
            dyn_captured_exprs.push(cap_expr);
            q_args.push(format!("getCapture(ctx, capBase + {slot_idx})"));
        }
    }
    for e in 0..expected_ev_arity {
        q_args.push(format!("ev{e}"));
    }
    while q_args.len() < 3 {
        q_args.push("undefined".to_owned());
    }

    let elem_arg = if spec.fixed_lens_tag > 0 && spec.row_index_ident.is_none() {
        "-1"
    } else {
        "elemIdx"
    };
    extra_decls.push(format!(
        "function {hfn_name}(ctx: number, instId: number, elemIdx: number, capBase: number, ev0?: unknown, ev1?: unknown): void {{ enqueueTx(ctx, {}, instId, {elem_arg}, {}, {}, {}, {}, {}); }}\nconst {hid_const}: number = registerStaticHandler({hfn_name});",
        spec.tx_id,
        q_args[0],
        q_args[1],
        q_args[2],
        spec.path_lo,
        spec.path_hi
    ));

    Ok(Some(LoweredEventTx {
        handler_const: hid_const,
        captured_exprs: dyn_captured_exprs,
        row_index_ident: spec.row_index_ident,
    }))
}

struct CompiledTxCallSpec {
    tx_id: i32,
    fixed_lens_tag: i32,
    captured_exprs: Vec<String>,
    row_index_ident: Option<String>,
    path_lo: u32,
    path_hi: u32,
}

fn resolve_target_focus_spec(
    target_raw: &str,
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
    fn_name: &str,
) -> Result<(String, i32, Option<String>), String> {
    let clean = try_unwrap_focus_call(target_raw)?
        .unwrap_or_else(|| strip_outer_parens(target_raw).to_owned());
    if let Some(b) = focus_scope.get(&clean) {
        return Ok((
            b.state_type.clone(),
            b.fixed_lens_tag,
            b.row_index_ident.clone(),
        ));
    }
    // Check `s.field` inline target!
    if let Some((base, field)) = clean.split_once('.')
        && is_valid_ident(base.trim())
        && is_valid_ident(field.trim())
        && let Some(base_b) = focus_scope.get(base.trim())
        && let Some(raw_fty) = elm.lookup_field_type(&base_b.state_type, field.trim())
    {
        let slice_type = unwrap_focus_or_draft_type(&raw_fty)
            .unwrap_or(&raw_fty)
            .to_owned();
        let tag = elm.register_lens(LensPathKind::Field {
            root_type: base_b.state_type.clone(),
            field_name: field.trim().to_owned(),
            slice_type: slice_type.clone(),
        });
        return Ok((slice_type, tag, None));
    }
    Err(format!(
        "cannot resolve Focus target `{target_raw}` in `{fn_name}`; pass a `Focus<MyState>` parameter or `$focus(s.slice)`"
    ))
}

fn compile_inline_tx_call(
    call_src: &str,
    expected_ev_arity: usize,
    dynamic_scope_vars: &[(&str, &str)],
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
    extra_decls: &mut Vec<String>,
    fn_name: &str,
) -> Result<CompiledTxCallSpec, String> {
    let mut q = "$tx".len();
    let bytes = call_src.as_bytes();
    while q < bytes.len() && bytes[q].is_ascii_whitespace() {
        q += 1;
    }
    if q < bytes.len() && bytes[q] == b'<' {
        q = find_matching_delim(call_src, q, b'<', b'>')? + 1;
        while q < bytes.len() && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
    }
    let close_p = find_matching_delim(call_src, q, b'(', b')')?;
    let args = split_top_level_args(&call_src[q + 1..close_p])?;
    if args.len() != 2 {
        return Err(format!(
            "$tx(...) in {fn_name} expects 2 arguments `(target, recipe)`"
        ));
    }
    let (target_type, fixed_lens_tag, row_index_ident) =
        resolve_target_focus_spec(&args[0], focus_scope, elm, fn_name)?;
    let parsed = parse_arrow_or_fn_recipe(&args[1], fn_name)?;
    let draft_param = parsed
        .params
        .first()
        .ok_or_else(|| format!("$tx in {fn_name} requires a draft parameter"))?;

    // Determine event parameters vs optional trailing `fx: Fx`
    let mut has_fx = false;
    let mut ev_params: Vec<&ParamSpec> = Vec::new();
    for (idx, p) in parsed.params[1..].iter().enumerate() {
        let is_last = idx + 2 == parsed.params.len();
        let is_fx = p.name == "fx" || p.type_ann.as_deref().is_some_and(|t| t.trim() == "Fx");
        if is_last
            && is_fx
            && (parsed.params.len() - 1 > expected_ev_arity || expected_ev_arity == 0)
        {
            has_fx = true;
        } else {
            ev_params.push(p);
        }
    }

    // Collect free dynamic scope variables captured by `parsed.body` (excluding recipe's own params & target ident!)
    let mut own_bound = FxHashSet::default();
    for p in &parsed.params {
        for bn in &p.bound_names {
            own_bound.insert(bn.as_str());
        }
    }
    let target_ident = strip_outer_parens(&args[0]);
    let mut candidate_names = Vec::new();
    let mut candidate_types = FxHashMap::default();
    for &(vname, vty) in dynamic_scope_vars {
        if !own_bound.contains(vname) && vname != target_ident {
            candidate_names.push(vname.to_owned());
            candidate_types.insert(vname.to_owned(), vty.to_owned());
        }
    }

    // If any captured var is a struct/object and the body only reads `item.field` (e.g. `item.id`),
    // keep `item` or capture scalar — capturing `item.id` vs `item` works cleanly, and for `row_index_ident`
    // if it's ONLY used as the row lens index we don't even waste a capture slot unless referenced in body!
    let captured_vars = collect_referenced_candidates(&parsed.body, &candidate_names);

    let rewritten = rewrite_draft_recipe_body(&draft_param.name, &target_type, &parsed.body)?;
    let tx_fn_name = format!("__tx_{fn_name}_{}", elm.next_tx_id);

    let mut fn_params = vec![format!("{}: {target_type}", draft_param.name)];
    for cv in &captured_vars {
        let cty = candidate_types
            .get(cv)
            .cloned()
            .unwrap_or_else(|| "unknown".to_owned());
        fn_params.push(format!("{cv}: {cty}"));
    }
    for ep in &ev_params {
        let ety = ep.type_ann.clone().unwrap_or_else(|| "unknown".to_owned());
        fn_params.push(format!("{}: {ety}", ep.name));
    }
    if has_fx {
        let fx_name = parsed
            .params
            .last()
            .map(|p| p.name.as_str())
            .unwrap_or("fx");
        fn_params.push(format!("{fx_name}: Fx"));
    }

    extra_decls.push(format!(
        "function {tx_fn_name}({}): {target_type} {{\n{}\n}}",
        fn_params.join(", "),
        rewritten.code
    ));

    let (path_lo, path_hi) =
        compute_tx_dirty_bits(elm, fixed_lens_tag, &target_type, &rewritten.dirty_fields);
    let num_total_args = captured_vars.len() + ev_params.len();
    let tx_id = elm.alloc_tx(RegisteredTx {
        tx_id: 0,
        fn_name: tx_fn_name,
        target_state_type: target_type,
        fixed_lens_tag,
        num_total_args,
        has_fx,
    });

    Ok(CompiledTxCallSpec {
        tx_id,
        fixed_lens_tag,
        captured_exprs: captured_vars,
        row_index_ident,
        path_lo,
        path_hi,
    })
}

fn compile_bind_tx_call(
    call_src: &str,
    expected_ev_arity: usize,
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
    fn_name: &str,
) -> Result<CompiledTxCallSpec, String> {
    let mut q = "bindTx".len();
    let bytes = call_src.as_bytes();
    while q < bytes.len() && bytes[q].is_ascii_whitespace() {
        q += 1;
    }
    if q < bytes.len() && bytes[q] == b'<' {
        q = find_matching_delim(call_src, q, b'<', b'>')? + 1;
        while q < bytes.len() && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
    }
    let close_p = find_matching_delim(call_src, q, b'(', b')')?;
    let args = split_top_level_args(&call_src[q + 1..close_p])?;
    if args.len() < 2 {
        return Err(format!(
            "bindTx(...) in {fn_name} expects `(target, txDef, ...boundArgs)`"
        ));
    }
    let (target_type, fixed_lens_tag, row_index_ident) =
        resolve_target_focus_spec(&args[0], focus_scope, elm, fn_name)?;
    let tx_ident = args[1].trim();
    let meta = elm.named_txs.get(tx_ident).cloned().ok_or_else(|| {
        format!("unknown `defineTx` identifier `{tx_ident}` in bindTx in {fn_name}")
    })?;
    if target_type != "unknown" && meta.state_type != "unknown" && target_type != meta.state_type {
        return Err(format!(
            "bindTx target type `{target_type}` does not match `{tx_ident}` state type `{}` in {fn_name}",
            meta.state_type
        ));
    }

    let bound_args: Vec<String> = args[2..]
        .iter()
        .map(|a| erase_inline_focus_calls(a))
        .collect::<Result<_, _>>()?;
    let total_args = meta
        .runtime_param_types
        .len()
        .max(bound_args.len() + expected_ev_arity);
    let (path_lo, path_hi) =
        compute_tx_dirty_bits(elm, fixed_lens_tag, &target_type, &meta.dirty_fields);

    let tx_id = elm.alloc_tx(RegisteredTx {
        tx_id: 0,
        fn_name: meta.fn_name,
        target_state_type: target_type,
        fixed_lens_tag,
        num_total_args: total_args,
        has_fx: meta.has_fx,
    });

    Ok(CompiledTxCallSpec {
        tx_id,
        fixed_lens_tag,
        captured_exprs: bound_args,
        row_index_ident,
        path_lo,
        path_hi,
    })
}

fn compute_tx_dirty_bits(
    elm: &mut ElmRegistry,
    fixed_lens_tag: i32,
    target_type: &str,
    dirty_fields: &[String],
) -> (u32, u32) {
    if fixed_lens_tag > 0
        && let Some(l) = elm.lenses.get((fixed_lens_tag - 1) as usize)
    {
        return (l.path_lo, l.path_hi);
    }
    // Check if `target_type` is a slice inside another struct
    let slice_bits = elm.path_bits_for_slice_type(target_type);
    if slice_bits != (ALL_PATHS_DIRTY, ALL_PATHS_DIRTY) {
        return slice_bits;
    }
    elm.path_bits_for_fields(dirty_fields)
}

/// Rewrites `$tx(...)` and `bindTx(...)` inside non-JSX functions (such as `subscriptions(s, sub)`
/// or helper functions) and inside non-event JSX props (`onRemove={$tx(...)}`, `onChange={$tx(...)}`).
#[allow(clippy::too_many_arguments)]
pub(super) fn transform_non_jsx_tx_calls_in_fn(
    fn_name: &str,
    params: &[ParamSpec],
    body_src: &str,
    inst_expr: &str,
    extra_scope_vars: &[(&str, &str)],
    parent_focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
    extra_decls: &mut Vec<String>,
) -> Result<String, String> {
    let mut focus_scope = parent_focus_scope.clone();
    let mut dyn_vars: Vec<(String, String)> = extra_scope_vars
        .iter()
        .map(|&(n, t)| (n.to_owned(), t.to_owned()))
        .collect();
    for p in params {
        if let Some(ty) = &p.type_ann {
            if let Some(inner) = unwrap_focus_or_draft_type(ty) {
                focus_scope.insert(
                    p.name.clone(),
                    ScopeFocusBinding {
                        state_type: inner.to_owned(),
                        fixed_lens_tag: 0,
                        row_index_ident: None,
                    },
                );
            }
            dyn_vars.push((p.name.clone(), ty.clone()));
        } else {
            for bn in &p.bound_names {
                dyn_vars.push((bn.clone(), "unknown".to_owned()));
            }
        }
    }
    for local in super::tokens::extract_local_names(body_src) {
        if !dyn_vars.iter().any(|(n, _)| n == &local) {
            dyn_vars.push((local, "unknown".to_owned()));
        }
    }
    let dyn_refs: Vec<(&str, &str)> = dyn_vars
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();

    rewrite_tx_and_focus_exprs(
        body_src,
        fn_name,
        inst_expr,
        &dyn_refs,
        &focus_scope,
        elm,
        extra_decls,
    )
}

pub(super) fn rewrite_tx_and_focus_exprs(
    src: &str,
    fn_name: &str,
    inst_expr: &str,
    dyn_vars: &[(&str, &str)],
    focus_scope: &FxHashMap<String, ScopeFocusBinding>,
    elm: &mut ElmRegistry,
    extra_decls: &mut Vec<String>,
) -> Result<String, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 128);
    let mut last = 0usize;
    let mut p = 0usize;

    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            p = next;
            continue;
        }
        let prev = if p > 0 { bytes[p - 1] } else { 0 };
        if !is_ident_continue(prev) {
            let kw_opt = if src[p..].starts_with("$tx")
                && bytes.get(p + 3).is_none_or(|&b| !is_ident_continue(b))
            {
                Some("$tx")
            } else if src[p..].starts_with("bindTx")
                && bytes.get(p + 6).is_none_or(|&b| !is_ident_continue(b))
            {
                Some("bindTx")
            } else {
                None
            };

            if let Some(kw) = kw_opt {
                let mut q = p + kw.len();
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
                    let call_slice = &src[p..=close_p];
                    let spec = if kw == "$tx" {
                        compile_inline_tx_call(
                            call_slice,
                            3, // allow up to 3 runtime callback args `(a0?, a1?, a2?)`
                            dyn_vars,
                            focus_scope,
                            elm,
                            extra_decls,
                            fn_name,
                        )?
                    } else {
                        compile_bind_tx_call(call_slice, 1, focus_scope, elm, fn_name)?
                    };

                    out.push_str(&erase_inline_focus_calls(&src[last..p])?);
                    let elem_code = spec.row_index_ident.as_deref().unwrap_or("-1");
                    let rem = 3usize.saturating_sub(spec.captured_exprs.len());
                    let rt_params: Vec<String> =
                        (0..rem).map(|i| format!("__a{i}?: unknown")).collect();
                    let mut q_args: Vec<String> = spec.captured_exprs.clone();
                    for i in 0..rem {
                        q_args.push(format!("__a{i}"));
                    }
                    while q_args.len() < 3 {
                        q_args.push("undefined".to_owned());
                    }

                    if spec.captured_exprs.is_empty() && inst_expr == "-1" && elem_code == "-1" {
                        // Hoist static zero-capture trigger function with globally unique name!
                        let trig_uid = elm.trig_counter;
                        elm.trig_counter += 1;
                        let trig_name = format!("__trig_{fn_name}_{}_{trig_uid}", spec.tx_id);
                        extra_decls.push(format!(
                            "function {trig_name}({}): void {{ enqueueTx(activeSession(), {}, -1, -1, {}, {}, {}, {}, {}); }}",
                            rt_params.join(", "),
                            spec.tx_id,
                            q_args[0],
                            q_args[1],
                            q_args[2],
                            spec.path_lo,
                            spec.path_hi
                        ));
                        out.push_str(&trig_name);
                    } else {
                        out.push_str(&format!(
                            "(({}): void => {{ enqueueTx(activeSession(), {}, {inst_expr}, {elem_code}, {}, {}, {}, {}, {}); }})",
                            rt_params.join(", "),
                            spec.tx_id,
                            q_args[0],
                            q_args[1],
                            q_args[2],
                            spec.path_lo,
                            spec.path_hi
                        ));
                    }

                    last = close_p + 1;
                    p = close_p + 1;
                    continue;
                }
            }
        }
        let c = src[p..].chars().next().unwrap();
        p += c.len_utf8();
    }
    out.push_str(&erase_inline_focus_calls(&src[last..])?);
    Ok(out)
}

/// Injects `step: __step_elm_app_N` into `mountElmApp({ ... })` and `mountPocketElmApp({ ... })`
/// calls across the combined bundle, emitting typed Perceus-optimal dispatchers!
pub(super) fn inject_elm_app_steppers(
    combined_src: &str,
    fn_param_first_types: &FxHashMap<String, String>,
    fn_return_types: &FxHashMap<String, String>,
    elm: &mut ElmRegistry,
) -> Result<String, String> {
    if elm.txs.is_empty() {
        return Ok(combined_src.to_owned());
    }
    let bytes = combined_src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 1024);
    let mut step_decls = Vec::new();
    let mut last = 0usize;
    let mut p = 0usize;

    while p < len {
        let next = skip_string_or_comment(combined_src, p)?;
        if next != p {
            p = next;
            continue;
        }
        let prev = if p > 0 { bytes[p - 1] } else { 0 };
        if !is_ident_continue(prev) {
            let mount_kw = if combined_src[p..].starts_with("mountElmApp")
                && bytes
                    .get(p + "mountElmApp".len())
                    .is_none_or(|&b| !is_ident_continue(b))
            {
                Some("mountElmApp")
            } else if combined_src[p..].starts_with("mountPocketElmApp")
                && bytes
                    .get(p + "mountPocketElmApp".len())
                    .is_none_or(|&b| !is_ident_continue(b))
            {
                Some("mountPocketElmApp")
            } else {
                None
            };

            if let Some(kw) = mount_kw {
                let mut q = p + kw.len();
                while q < len && bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
                let mut explicit_root_ty: Option<String> = None;
                if q < len && bytes[q] == b'<' {
                    let cg = find_matching_delim(combined_src, q, b'<', b'>')?;
                    explicit_root_ty = Some(combined_src[q + 1..cg].trim().to_owned());
                    q = cg + 1;
                    while q < len && bytes[q].is_ascii_whitespace() {
                        q += 1;
                    }
                }
                if q < len && bytes[q] == b'(' {
                    let close_p = find_matching_delim(combined_src, q, b'(', b')')?;
                    let spec_arg = combined_src[q + 1..close_p].trim();
                    if spec_arg.starts_with('{') && spec_arg.ends_with('}') {
                        let entries = split_top_level_args(&spec_arg[1..spec_arg.len() - 1])?;
                        let has_step = entries
                            .iter()
                            .any(|e| e.split(':').next().is_some_and(|k| k.trim() == "step"));
                        if !has_step {
                            let root_ty = explicit_root_ty.or_else(|| {
                                infer_root_state_from_spec(
                                    &entries,
                                    fn_param_first_types,
                                    fn_return_types,
                                )
                            });
                            if let Some(rty) = root_ty {
                                let step_idx = elm.step_counter;
                                elm.step_counter += 1;
                                let step_fn = format!("__step_elm_app_{step_idx}");
                                let decl = build_typed_stepper_fn(&step_fn, &rty, elm);
                                step_decls.push(decl);

                                let mut injected_props = format!(" step: {step_fn}, ");
                                if kw == "mountPocketElmApp" {
                                    let pstep_fn = format!("__pocket_step_{step_idx}");
                                    let pview_fn = format!("__pocket_view_{step_idx}");
                                    let view_ident = extract_spec_ident(&entries, "view");
                                    let sub_ident = extract_spec_ident(&entries, "subscriptions");
                                    step_decls.push(format!(
                                        "function {pstep_fn}(s: {rty}): {rty} {{\n  const ctx: number = activePocketContext();\n  if (queuedTxCount(ctx) === 0) {{ return s; }}\n  notePocketStepRan();\n  return {step_fn}(s, ctx);\n}}"
                                    ));
                                    if let Some(v_fn) = view_ident {
                                        let sub_stmt = if let Some(s_fn) = sub_ident {
                                            format!(
                                                "  if (consumePocketStepRan()) {{\n    const __sub: SubBuilder = beginPocketSubReconcile(ctx);\n    {s_fn}(s, __sub);\n    endPocketSubReconcile(ctx);\n  }}\n"
                                            )
                                        } else {
                                            "  if (consumePocketStepRan()) { flushSessionFx(ctx); }\n".to_owned()
                                        };
                                        step_decls.push(format!(
                                            "function {pview_fn}(s: {rty}): void {{\n  const ctx: number = activePocketContext();\n{sub_stmt}  if (hasAnyDirtyWork(ctx)) {{\n    beginRender(ctx);\n    {v_fn}(s, ctx);\n    clearDirtyPaths(ctx);\n  }}\n}}"
                                        ));
                                        injected_props = format!(
                                            " step: {step_fn}, pocketStep: {pstep_fn}, pocketView: {pview_fn}, "
                                        );
                                    } else {
                                        injected_props =
                                            format!(" step: {step_fn}, pocketStep: {pstep_fn}, ");
                                    }
                                }

                                // Splice injected props right after `{` of spec object!
                                let brace_open_offset =
                                    combined_src[q + 1..close_p].find('{').unwrap() + q + 1;
                                out.push_str(&combined_src[last..=brace_open_offset]);
                                out.push_str(&injected_props);
                                last = brace_open_offset + 1;
                                p = close_p + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        let c = combined_src[p..].chars().next().unwrap();
        p += c.len_utf8();
    }
    out.push_str(&combined_src[last..]);

    if step_decls.is_empty() {
        Ok(out)
    } else {
        Ok(format!("{out}\n{}\n", step_decls.join("\n\n")))
    }
}

fn extract_spec_ident(entries: &[String], prop_key: &str) -> Option<String> {
    for e in entries {
        let (k, v) = if let Some((k, v)) = e.split_once(':') {
            (k.trim(), v.trim())
        } else {
            (e.trim(), e.trim())
        };
        if k == prop_key && is_valid_ident(v) {
            return Some(v.to_owned());
        }
    }
    None
}

fn infer_root_state_from_spec(
    entries: &[String],
    fn_param_first_types: &FxHashMap<String, String>,
    fn_return_types: &FxHashMap<String, String>,
) -> Option<String> {
    for e in entries {
        let (k, v) = if let Some((k, v)) = e.split_once(':') {
            (k.trim(), v.trim())
        } else {
            (e.trim(), e.trim())
        };
        if k == "view"
            && is_valid_ident(v)
            && let Some(pty) = fn_param_first_types.get(v)
        {
            return Some(unwrap_focus_or_draft_type(pty).unwrap_or(pty).to_owned());
        }
        if k == "init"
            && is_valid_ident(v)
            && let Some(rty) = fn_return_types.get(v)
        {
            return Some(rty.clone());
        }
    }
    None
}

fn build_typed_stepper_fn(step_fn_name: &str, root_type: &str, elm: &ElmRegistry) -> String {
    let mut branches = Vec::new();
    let mut helper_decls = Vec::new();

    for tx in &elm.txs {
        let mut call_args = Vec::new();
        if tx.num_total_args >= 1 {
            call_args.push("queuedTxArg0(ctx, __i) as never".to_owned());
        }
        if tx.num_total_args >= 2 {
            call_args.push("queuedTxArg1(ctx, __i) as never".to_owned());
        }
        if tx.num_total_args >= 3 {
            call_args.push("queuedTxArg2(ctx, __i) as never".to_owned());
        }
        if tx.has_fx {
            call_args.push("__fx".to_owned());
        }
        let extra_args = if call_args.is_empty() {
            String::new()
        } else {
            format!(", {}", call_args.join(", "))
        };

        // Case 1: Target IS `root_type` directly
        if tx.target_state_type == root_type && tx.fixed_lens_tag == 0 {
            branches.push(format!(
                "    if (__id === {}) {{\n      __acc = {}(__acc{extra_args});\n    }}",
                tx.tx_id, tx.fn_name
            ));
            continue;
        }

        // Case 2: Fixed lens tag known at `$tx` site
        if tx.fixed_lens_tag > 0
            && let Some(lens) = elm.lenses.get((tx.fixed_lens_tag - 1) as usize)
            && let Some(code) = emit_lens_apply_stmt(
                step_fn_name,
                &lens.kind,
                root_type,
                &tx.fn_name,
                &extra_args,
                &mut helper_decls,
            )
        {
            branches.push(format!("    if (__id === {}) {{\n{code}\n    }}", tx.tx_id));
            continue;
        }

        // Case 3: Dynamic lens tag from component instance (`queuedTxLensTag`) OR unique field match on `root_type`
        let matching_lenses: Vec<&LensInstanceDef> = elm
            .lenses
            .iter()
            .filter(|l| match &l.kind {
                LensPathKind::Field {
                    root_type: rt,
                    slice_type,
                    ..
                } => rt == root_type && slice_type == &tx.target_state_type,
                LensPathKind::RootArrayElem {
                    root_type: rt,
                    elem_type,
                    ..
                } => rt == root_type && elem_type == &tx.target_state_type,
                LensPathKind::NestedArrayElem {
                    root_type: rt,
                    elem_type,
                    ..
                } => rt == root_type && elem_type == &tx.target_state_type,
            })
            .collect();

        if matching_lenses.len() == 1 {
            if let Some(code) = emit_lens_apply_stmt(
                step_fn_name,
                &matching_lenses[0].kind,
                root_type,
                &tx.fn_name,
                &extra_args,
                &mut helper_decls,
            ) {
                branches.push(format!("    if (__id === {}) {{\n{code}\n    }}", tx.tx_id));
            }
        } else if matching_lenses.len() > 1 {
            let mut sub_ifs = Vec::new();
            for l in &matching_lenses {
                if let Some(code) = emit_lens_apply_stmt(
                    step_fn_name,
                    &l.kind,
                    root_type,
                    &tx.fn_name,
                    &extra_args,
                    &mut helper_decls,
                ) {
                    let kw = if sub_ifs.is_empty() { "if" } else { "else if" };
                    sub_ifs.push(format!(
                        "      {kw} (__ltag === {}) {{\n{code}\n      }}",
                        l.tag
                    ));
                }
            }
            if !sub_ifs.is_empty() {
                branches.push(format!(
                    "    if (__id === {}) {{\n      const __ltag: number = queuedTxLensTag(ctx, __i);\n{}\n    }}",
                    tx.tx_id,
                    sub_ifs.join("\n")
                ));
            }
        } else if let Some(fields) = elm.interfaces.get(root_type) {
            // Fallback: check if `root_type` has a unique field of `tx.target_state_type`
            let direct_fields: Vec<&String> = fields
                .iter()
                .filter(|(_, fty)| {
                    unwrap_focus_or_draft_type(fty).unwrap_or(fty) == tx.target_state_type
                })
                .map(|(fname, _)| fname)
                .collect();
            if direct_fields.len() == 1 {
                let f = direct_fields[0];
                branches.push(format!(
                    "    if (__id === {}) {{\n      __acc = {{ ...__acc, {f}: {}(__acc.{f}{extra_args}) }};\n    }}",
                    tx.tx_id, tx.fn_name
                ));
            }
        }
    }

    let chain = branches.join(" else ");
    let helpers_prefix = if helper_decls.is_empty() {
        String::new()
    } else {
        format!("{}\n", helper_decls.join("\n"))
    };

    format!(
        "{helpers_prefix}function {step_fn_name}(s: {root_type}, ctx: number): {root_type} {{\n  let __acc: {root_type} = s;\n  const __n: number = queuedTxCount(ctx);\n  const __fx: Fx = sessionFx(ctx);\n  for (let __i = 0; __i < __n; __i = __i + 1) {{\n    const __id: number = queuedTxId(ctx, __i);\n{chain}\n  }}\n  clearQueuedTxs(ctx);\n  return __acc;\n}}"
    )
}

fn emit_lens_apply_stmt(
    step_fn_name: &str,
    kind: &LensPathKind,
    root_type: &str,
    tx_fn: &str,
    extra_args: &str,
    helper_decls: &mut Vec<String>,
) -> Option<String> {
    match kind {
        LensPathKind::Field {
            root_type: rt,
            field_name,
            ..
        } if rt == root_type => Some(format!(
            "      __acc = {{ ...__acc, {field_name}: {tx_fn}(__acc.{field_name}{extra_args}) }};"
        )),
        LensPathKind::RootArrayElem {
            root_type: rt,
            arr_field,
            ..
        } if rt == root_type => Some(format!(
            "      const __eidx: number = queuedTxElemIdx(ctx, __i);\n      if (__eidx >= 0 && __eidx < __acc.{arr_field}.length) {{\n        __acc = {{ ...__acc, {arr_field}: __acc.{arr_field}.with(__eidx, {tx_fn}(__acc.{arr_field}[__eidx]{extra_args})) }};\n      }}"
        )),
        LensPathKind::NestedArrayElem {
            root_type: rt,
            slice_field,
            slice_type,
            arr_field,
            ..
        } if rt == root_type => {
            // Emit a 1-level Perceus helper with a globally unique name so BOTH
            // `TakeUniqueSlot(acc, slice_field)` AND `TakeUniqueSlot(slice, arr_field) + TakeUniqueElem + ReuseArrayWith`
            // hit 100% in-place reuse with zero helper-name collisions across apps/lenses!
            let helper = format!("__lens_{step_fn_name}_{}", helper_decls.len());
            helper_decls.push(format!(
                "function {helper}(__sub: {slice_type}, ctx: number, __i: number, __eidx: number, __fx: Fx): {slice_type} {{\n  return {{ ...__sub, {arr_field}: __sub.{arr_field}.with(__eidx, {tx_fn}(__sub.{arr_field}[__eidx]{extra_args})) }};\n}}"
            ));
            Some(format!(
                "      const __eidx: number = queuedTxElemIdx(ctx, __i);\n      if (__eidx >= 0 && __eidx < __acc.{slice_field}.{arr_field}.length) {{\n        __acc = {{ ...__acc, {slice_field}: {helper}(__acc.{slice_field}, ctx, __i, __eidx, __fx) }};\n      }}"
            ))
        }
        _ => None,
    }
}
