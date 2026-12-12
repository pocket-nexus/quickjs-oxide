//! Native TSX / JSX parsing inside the engine's own front-end [`Parser`]
//! (`docs/perceus-ui/design.md#d9-one-front-end-the-existing-one`,
//! `docs/perceus-ui/implementation.md#22-the-front-end`).
//!
//! Active exclusively when `parser.tsx` is `true` (`.tsx` files under `feature = "ui"`).
//! Ordinary `.js`, `.mjs`, `.cjs`, `.ts`, `.mts`, `.cts` compilation never enters this module.
#![allow(dead_code)]

use crate::engine::api::error::Error;
use crate::engine::code::bytecode::Instruction;
use crate::engine::compiler::lexer::{LexicalGoal, Position, Punctuator, Span, TokenKind};
use crate::engine::compiler::model::ir::{FunctionId, IdentifierAccess, IrConstant, IrOp};
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::lex_error;
use crate::engine::compiler::ui::front_end::{UiMarkKind, UiTypeExpr};
use crate::engine::value::{JsString, PrimitiveValue as Value};
use std::ops::Range;

/// Whether `filename` carries a `.tsx` extension (case-insensitive).
#[must_use]
pub fn is_tsx_filename(filename: &str) -> bool {
    let bytes = filename.as_bytes();
    bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".tsx")
}

/// True when a JSX element tag name refers to a lexical JS binding or member path
/// (`View`, `__pui_FocusRegion`, `$Slot`, `UI.Card`, `ns.Item`) rather than an
/// intrinsic string tag (`div`, `my-widget`, `svg:path`).
#[must_use]
pub fn is_lexical_jsx_tag(tag: &str) -> bool {
    if tag.is_empty() || tag.contains(':') || tag.contains('-') {
        return false;
    }
    if tag.contains('.') {
        return true;
    }
    let first = tag.as_bytes()[0];
    !first.is_ascii_lowercase()
}

/// Recorded JSX View Description node produced directly during front-end parsing.
#[derive(Clone, Debug)]
pub struct FrontEndJsxNode {
    pub id: usize,
    pub owner_function: FunctionId,
    /// `None` for a JSX Fragment `<>...</>`, `Some("View")` / `Some("UI.Card")` for an element.
    pub tag: Option<String>,
    /// Post-resolution expression marker resolving lexical component/builtin tag names (`View`, `UI.Card`).
    pub tag_mark_expr_id: Option<u32>,
    pub type_args_raw: Option<String>,
    pub(in crate::engine::compiler) type_args: Vec<UiTypeExpr>,
    pub attributes: Vec<FrontEndJsxAttr>,
    pub children: Vec<FrontEndJsxChild>,
    pub self_closing: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum FrontEndJsxAttr {
    Named {
        name: String,
        name_span: Span,
        value: FrontEndJsxAttrValue,
        span: Span,
    },
    Spread {
        expr_span: Span,
        ir_ops: Range<usize>,
        mark_expr_id: Option<u32>,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub enum FrontEndJsxAttrValue {
    /// Boolean shorthand `<Show keepAlive>` (`true`).
    BoolShorthand,
    /// String attribute `<View class="row">`.
    String { value: String, span: Span },
    /// Expression attribute `<View onPress={() => toggle(item)}>`.
    Expr {
        expr_span: Span,
        ir_ops: Range<usize>,
        mark_expr_id: Option<u32>,
        child_functions: Range<usize>,
    },
    /// Nested JSX element/fragment directly on an attribute `<Show fallback=<Empty />>`.
    Jsx(usize),
}

#[derive(Clone, Debug)]
pub enum FrontEndJsxChild {
    Text {
        value: String,
        raw: String,
        span: Span,
    },
    Element(usize),
    Expr {
        is_spread: bool,
        expr_span: Span,
        ir_ops: Range<usize>,
        mark_expr_id: Option<u32>,
        child_functions: Range<usize>,
        span: Span,
    },
}

/// Advance a [`Position`] over `text` using ECMAScript line-terminator rules
/// (`\r\n` as one newline, `\n`, `\r`, U+2028, U+2029).
#[must_use]
pub fn advance_position_over_str(mut pos: Position, text: &str) -> Position {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        pos.byte_offset += ch.len_utf8();
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let nl = chars.next().unwrap_or('\n');
                pos.byte_offset += nl.len_utf8();
            }
            pos.line += 1;
            pos.column = 1;
        } else if matches!(ch, '\n' | '\u{2028}' | '\u{2029}') {
            pos.line += 1;
            pos.column = 1;
        } else {
            pos.column += 1;
        }
    }
    pos
}

/// Scan raw JSX child text from `start` until `<`, `{`, `>`, `}`, or EOF.
/// Returns `(raw_slice, end_pos, offending_unescaped_char)`.
#[must_use]
pub fn scan_raw_jsx_text(
    source: &str,
    start: Position,
) -> (&str, Position, Option<(char, Position)>) {
    let tail = &source[start.byte_offset..];
    let mut pos = start;
    let mut chars = tail.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if matches!(ch, '<' | '{') {
            break;
        }
        if matches!(ch, '>' | '}') {
            let taken = &source[start.byte_offset..pos.byte_offset];
            return (taken, pos, Some((ch, pos)));
        }
        let _ = chars.next();
        pos.byte_offset += ch.len_utf8();
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let nl = chars.next().unwrap_or('\n');
                pos.byte_offset += nl.len_utf8();
            }
            pos.line += 1;
            pos.column = 1;
        } else if matches!(ch, '\n' | '\u{2028}' | '\u{2029}') {
            pos.line += 1;
            pos.column = 1;
        } else {
            pos.column += 1;
        }
    }
    (&source[start.byte_offset..pos.byte_offset], pos, None)
}

/// Scan a JSX string attribute (`"..."` or `'...'`) starting at `quote_start` (which points at `"` or `'`).
/// JSX string attributes allow literal newlines and do NOT interpret `\` escapes; HTML entities are decoded.
pub fn scan_jsx_string_attr(source: &str, quote_start: Position) -> Result<(String, Span), Span> {
    let bytes = source.as_bytes();
    let quote = bytes[quote_start.byte_offset] as char;
    let mut pos = Position {
        byte_offset: quote_start.byte_offset + 1,
        line: quote_start.line,
        column: quote_start.column + 1,
    };
    let content_start = pos.byte_offset;
    let tail = &source[content_start..];
    let mut chars = tail.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == quote {
            let raw_body = &source[content_start..pos.byte_offset];
            pos.byte_offset += 1;
            pos.column += 1;
            let decoded = decode_jsx_entities(raw_body);
            return Ok((decoded, Span::new(quote_start, pos)));
        }
        pos.byte_offset += ch.len_utf8();
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let nl = chars.next().unwrap_or('\n');
                pos.byte_offset += nl.len_utf8();
            }
            pos.line += 1;
            pos.column = 1;
        } else if matches!(ch, '\n' | '\u{2028}' | '\u{2029}') {
            pos.line += 1;
            pos.column = 1;
        } else {
            pos.column += 1;
        }
    }
    Err(Span::new(quote_start, pos))
}

/// Standard JSX child text whitespace normalization + HTML entity decoding.
#[must_use]
pub fn normalize_jsx_text(raw: &str) -> Option<String> {
    if !raw.contains(['\n', '\r']) {
        if raw.is_empty() {
            return None;
        }
        return Some(decode_jsx_entities(raw));
    }
    let lines: Vec<&str> = raw.split('\n').collect();
    let mut parts: Vec<String> = Vec::new();
    let total = lines.len();
    for (idx, raw_line) in lines.into_iter().enumerate() {
        let mut line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if idx > 0 {
            line = line.trim_start_matches([' ', '\t']);
        }
        if idx + 1 < total {
            line = line.trim_end_matches([' ', '\t']);
        }
        if !line.is_empty() {
            parts.push(decode_jsx_entities(line));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Decode standard HTML / XML character references in JSX text and string attributes.
#[must_use]
pub fn decode_jsx_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            if !entity.is_empty()
                && entity.len() <= 16
                && let Some(ch) = resolve_jsx_entity(entity)
            {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn resolve_jsx_entity(entity: &str) -> Option<char> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(dec) = entity.strip_prefix('#') {
        return dec.parse::<u32>().ok().and_then(char::from_u32);
    }
    Some(match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00A0}',
        "middot" => '\u{00B7}',
        "bull" => '\u{2022}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "hellip" => '\u{2026}',
        "copy" => '\u{00A9}',
        _ => return None,
    })
}

impl<'source> Parser<'source> {
    /// True when `.tsx` mode disambiguates `<...>(...) => ...` IN FAVOR of JSX
    /// rather than a TypeScript generic arrow function.
    ///
    /// In `.tsx`:
    /// - `<>...</>` is ALWAYS a JSX Fragment!
    /// - `<T,>(x: T) => ...`, `<T extends U>(x: T) => ...`, `<T = U>(x: T) => ...` are generic arrows.
    /// - Unconstrained `<Tag>(text) => ...</Tag>` is JSX if a matching `</Tag>` exists; if no `,`/`extends`/`=`
    ///   and no `</Tag>`, `<T>(x: T) => x` is still permitted when `(...)` has a type annotation or arrow!
    pub(in crate::engine::compiler) fn tsx_generic_arrow_disallowed(&self, span: Span) -> bool {
        if !self.tsx {
            return false;
        }
        let mut lexer = self.lexer.clone();
        lexer.seek(span.start);
        let Ok(less) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return true;
        };
        if !matches!(less.kind, TokenKind::Punctuator(Punctuator::Less)) {
            return true;
        }
        let Ok(first) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return true;
        };
        // `<>` is always a JSX fragment in TSX.
        if matches!(first.kind, TokenKind::Punctuator(Punctuator::Greater)) {
            return true;
        }
        // Check if `<...>` contains `,`, `extends`, `=`, or `const`:
        let tag_ident = match &first.kind {
            TokenKind::Identifier(id) => Some(id.raw),
            _ => None,
        };
        let Ok(second) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return true;
        };
        if matches!(second.kind, TokenKind::Punctuator(Punctuator::Greater)) {
            // Bare `<Ident>(...) => ...`: only disallow if `</Ident>` appears later in source!
            if let Some(tag) = tag_ident {
                let tail = &self.lexer.source()[second.span.end.byte_offset..];
                let close_pat = format!("</{tag}>");
                if tail.contains(&close_pat) {
                    return true;
                }
            }
        }
        false
    }

    /// Parse an outermost JSX Element or JSX Fragment in primary-expression position.
    /// Records the complete [`FrontEndJsxNode`] View Description tree and pushes one
    /// placeholder value onto the `FunctionBuilder` operand stack so all nested `{expr}`
    /// bindings, arrow closures, and scopes undergo the engine's full `resolve_identifiers` pass.
    pub(in crate::engine::compiler) fn parse_jsx_primary(&mut self) -> Result<(), Error> {
        let (node_id, end_pos) = self.parse_jsx_node_inner()?;
        self.seek_and_scan_div(end_pos)?;
        self.emit(IrOp::UiJsx(node_id as u32))?;
        self.anonymous_function_definition = None;
        Ok(())
    }

    fn seek_and_scan_div(&mut self, pos: Position) -> Result<(), Error> {
        self.lookahead_invalidate_from(pos.byte_offset);
        self.lexer.seek(pos);
        self.previous_end = Some(pos.byte_offset);
        let context = self.lexer.context();
        self.lexer
            .next_token_into(LexicalGoal::Div, &mut self.token)
            .map_err(lex_error)?;
        self.token_context = (context, LexicalGoal::Div);
        Ok(())
    }

    /// Parses one JSX element or fragment starting at `<` (`self.current()`),
    /// returning `(node_id, end_position_immediately_after_closing_gt)` WITHOUT
    /// advancing the JS token scanner past `>` (so an enclosing JSX element can
    /// immediately scan raw JSX text bytes after `>`!).
    fn parse_jsx_node_inner(&mut self) -> Result<(usize, Position), Error> {
        if !self.is_punctuator(Punctuator::Less) {
            return Err(self.syntax_here("expecting '<' to start JSX element"));
        }
        let open_start = self.current().span.start;
        let owner_function = self.current_function;
        self.advance()?; // consume `<`

        // 1. JSX Fragment `<> ... </>`
        if self.is_punctuator(Punctuator::Greater) {
            let gt_end = self.current().span.end;
            let (children, end_pos) = self.parse_jsx_children(None, gt_end, open_start)?;
            let id = self.jsx_views.len();
            self.jsx_views.push(FrontEndJsxNode {
                id,
                owner_function,
                tag: None,
                tag_mark_expr_id: None,
                type_args_raw: None,
                type_args: Vec::new(),
                attributes: Vec::new(),
                children,
                self_closing: false,
                span: Span::new(open_start, end_pos),
            });
            return Ok((id, end_pos));
        }

        // 2. JSX Element `<TagName<TypeArgs> ...attrs... />` or `<TagName ...>...</TagName>`
        let (tag_name, tag_span) = self.parse_jsx_element_name()?;
        let tag_mark_expr_id = if self.ui_mode && is_lexical_jsx_tag(&tag_name) {
            let eid = self.ui_meta.alloc_jsx_expr_id();
            let start_mid = self.ui_meta.push_mark(UiMarkKind::JsxExprStart(eid));
            self.emit(IrOp::UiMark(start_mid))?;
            let mut parts = tag_name.split('.');
            let root = parts.next().unwrap_or("");
            if root == "this" {
                self.emit_instruction(Instruction::PushThis)?;
            } else {
                let root_id = self.names.intern(root);
                self.emit_identifier(root_id, tag_span, IdentifierAccess::Get)?;
            }
            for member in parts {
                let js_str = JsString::try_from_utf8(member)?;
                let key = self.add_constant(IrConstant::Primitive(Value::String(js_str)))?;
                self.emit_instruction(Instruction::GetField(key))?;
            }
            self.emit_instruction(Instruction::Drop)?;
            let end_mid = self.ui_meta.push_mark(UiMarkKind::JsxExprEnd(eid));
            self.emit(IrOp::UiMark(end_mid))?;
            Some(eid)
        } else {
            None
        };

        // Optional TypeScript generic type arguments `<Stack<Route> ...>`
        let (type_args_raw, type_args) = if self.is_punctuator(Punctuator::Less) {
            let ta_start = self.current().span.start.byte_offset;
            self.parse_ts_type_arguments()?;
            let ta_end = self
                .previous_end
                .unwrap_or(self.current().span.start.byte_offset);
            let captured = if self.ui_mode {
                core::mem::take(&mut self.ui_meta.last_type_args)
            } else {
                Vec::new()
            };
            (
                Some(self.lexer.source()[ta_start..ta_end].to_owned()),
                captured,
            )
        } else {
            (None, Vec::new())
        };

        // 3. Attributes
        let mut attributes = Vec::new();
        while !self.is_punctuator(Punctuator::Greater)
            && !self.is_punctuator(Punctuator::Divide)
            && !self.at_eof()
        {
            if self.is_punctuator(Punctuator::LeftBrace) {
                let attr_start = self.current().span.start;
                self.advance()?; // `{`
                if !self.consume_punctuator(Punctuator::Ellipsis)? {
                    return Err(self.syntax_here("expecting '...' in JSX spread attribute"));
                }
                let expr_start = self.current().span.start;
                let mark_expr_id = if self.ui_mode {
                    let eid = self.ui_meta.alloc_jsx_expr_id();
                    let mid = self.ui_meta.push_mark(UiMarkKind::JsxExprStart(eid));
                    self.emit(IrOp::UiMark(mid))?;
                    Some(eid)
                } else {
                    None
                };
                let op_start = self.current_ir().ops.len();
                self.parse_assignment_allow_in()?;
                self.emit_instruction(Instruction::Drop)?;
                let op_end = self.current_ir().ops.len();
                if let Some(eid) = mark_expr_id {
                    let mid = self.ui_meta.push_mark(UiMarkKind::JsxExprEnd(eid));
                    self.emit(IrOp::UiMark(mid))?;
                }
                let expr_end = self.current().span.start;
                if !self.is_punctuator(Punctuator::RightBrace) {
                    return Err(self.syntax_here("expecting '}' after JSX spread attribute"));
                }
                let attr_end = self.current().span.end;
                self.advance()?;
                attributes.push(FrontEndJsxAttr::Spread {
                    expr_span: Span::new(expr_start, expr_end),
                    ir_ops: op_start..op_end,
                    mark_expr_id,
                    span: Span::new(attr_start, attr_end),
                });
                continue;
            }

            let (attr_name, name_span) = self.parse_jsx_attribute_name()?;
            if self.consume_punctuator(Punctuator::Equal)? {
                // Check raw source character at `self.current().span.start` in case of multiline JSX string!
                let val_start = self.current().span.start;
                let first_byte = self
                    .lexer
                    .source()
                    .as_bytes()
                    .get(val_start.byte_offset)
                    .copied();
                if matches!(first_byte, Some(b'"' | b'\'')) {
                    let (decoded, str_span) = scan_jsx_string_attr(self.lexer.source(), val_start)
                        .map_err(|sp| Error::syntax("unterminated JSX string literal", sp))?;
                    self.seek_and_scan_div(str_span.end)?;
                    attributes.push(FrontEndJsxAttr::Named {
                        name: attr_name,
                        name_span,
                        value: FrontEndJsxAttrValue::String {
                            value: decoded,
                            span: str_span,
                        },
                        span: Span::new(name_span.start, str_span.end),
                    });
                } else if self.is_punctuator(Punctuator::LeftBrace) {
                    self.advance_expression_start()?; // consume `{`
                    if self.is_punctuator(Punctuator::RightBrace) {
                        return Err(
                            self.syntax_here("JSX attribute expression container cannot be empty")
                        );
                    }
                    let expr_start = self.current().span.start;
                    let mark_expr_id = if self.ui_mode {
                        let eid = self.ui_meta.alloc_jsx_expr_id();
                        let mid = self.ui_meta.push_mark(UiMarkKind::JsxExprStart(eid));
                        self.emit(IrOp::UiMark(mid))?;
                        Some(eid)
                    } else {
                        None
                    };
                    let op_start = self.current_ir().ops.len();
                    let fn_start = self.functions.len();
                    self.parse_assignment_allow_in()?;
                    self.emit_instruction(Instruction::Drop)?;
                    let op_end = self.current_ir().ops.len();
                    let fn_end = self.functions.len();
                    if let Some(eid) = mark_expr_id {
                        let mid = self.ui_meta.push_mark(UiMarkKind::JsxExprEnd(eid));
                        self.emit(IrOp::UiMark(mid))?;
                    }
                    let expr_end = self.current().span.start;
                    if !self.is_punctuator(Punctuator::RightBrace) {
                        return Err(
                            self.syntax_here("expecting '}' after JSX attribute expression")
                        );
                    }
                    let attr_end = self.current().span.end;
                    self.advance()?;
                    attributes.push(FrontEndJsxAttr::Named {
                        name: attr_name,
                        name_span,
                        value: FrontEndJsxAttrValue::Expr {
                            expr_span: Span::new(expr_start, expr_end),
                            ir_ops: op_start..op_end,
                            mark_expr_id,
                            child_functions: fn_start..fn_end,
                        },
                        span: Span::new(name_span.start, attr_end),
                    });
                } else if self.is_punctuator(Punctuator::Less) {
                    let (child_id, child_end) = self.parse_jsx_node_inner()?;
                    self.seek_and_scan_div(child_end)?;
                    attributes.push(FrontEndJsxAttr::Named {
                        name: attr_name,
                        name_span,
                        value: FrontEndJsxAttrValue::Jsx(child_id),
                        span: Span::new(name_span.start, child_end),
                    });
                } else {
                    return Err(self.syntax_here(
                        "JSX attribute value must be a string literal or '{expression}'",
                    ));
                }
            } else {
                attributes.push(FrontEndJsxAttr::Named {
                    name: attr_name,
                    name_span,
                    value: FrontEndJsxAttrValue::BoolShorthand,
                    span: name_span,
                });
            }
        }

        // 4. Self-closing `/>` or opening `>` + children + `</TagName>`
        if self.is_punctuator(Punctuator::Divide) {
            self.advance()?; // `/`
            if !self.is_punctuator(Punctuator::Greater) {
                return Err(self.syntax_here("expecting '>' after '/' in self-closing JSX tag"));
            }
            let end_pos = self.current().span.end;
            let id = self.jsx_views.len();
            self.jsx_views.push(FrontEndJsxNode {
                id,
                owner_function,
                tag: Some(tag_name),
                tag_mark_expr_id,
                type_args_raw,
                type_args,
                attributes,
                children: Vec::new(),
                self_closing: true,
                span: Span::new(open_start, end_pos),
            });
            return Ok((id, end_pos));
        }

        if !self.is_punctuator(Punctuator::Greater) {
            return Err(self.syntax_here("expecting '>' or '/>' to close JSX opening tag"));
        }
        let gt_end = self.current().span.end;
        let (children, end_pos) = self.parse_jsx_children(Some(&tag_name), gt_end, open_start)?;
        let id = self.jsx_views.len();
        self.jsx_views.push(FrontEndJsxNode {
            id,
            owner_function,
            tag: Some(tag_name),
            tag_mark_expr_id,
            type_args_raw,
            type_args,
            attributes,
            children,
            self_closing: false,
            span: Span::new(open_start, end_pos),
        });
        Ok((id, end_pos))
    }

    fn parse_jsx_children(
        &mut self,
        expected_tag: Option<&str>,
        mut cursor: Position,
        open_start: Position,
    ) -> Result<(Vec<FrontEndJsxChild>, Position), Error> {
        let mut children = Vec::new();
        loop {
            let (raw_text, after_text, bad_char) = scan_raw_jsx_text(self.lexer.source(), cursor);
            if let Some((ch, bad_pos)) = bad_char {
                let bad_end = Position {
                    byte_offset: bad_pos.byte_offset + 1,
                    line: bad_pos.line,
                    column: bad_pos.column + 1,
                };
                return Err(Error::syntax(
                    format!(
                        "unexpected '{ch}' in JSX text; wrap it in '{{ \"{ch}\" }}' or an HTML entity"
                    ),
                    Span::new(bad_pos, bad_end),
                ));
            }
            if !raw_text.is_empty() {
                let raw_owned = raw_text.to_owned();
                if let Some(normalized) = normalize_jsx_text(&raw_owned) {
                    children.push(FrontEndJsxChild::Text {
                        value: normalized,
                        raw: raw_owned,
                        span: Span::new(cursor, after_text),
                    });
                }
            }
            cursor = after_text;
            if cursor.byte_offset >= self.lexer.source().len() {
                let label = expected_tag.unwrap_or("<>");
                return Err(Error::syntax(
                    format!("unterminated JSX element '<{label}>'"),
                    Span::new(open_start, cursor),
                ));
            }

            self.seek_and_scan_div(cursor)?;

            if self.is_punctuator(Punctuator::Less) {
                // Check for closing tag `</...>` without losing `<` if it's a child element.
                let less_pos = self.current().span.start;
                let next_is_slash = self
                    .lexer
                    .source()
                    .as_bytes()
                    .get(self.current().span.end.byte_offset..)
                    .is_some_and(|rest| {
                        let trimmed = rest
                            .iter()
                            .copied()
                            .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
                        trimmed == Some(b'/')
                    });
                if next_is_slash {
                    self.advance()?; // `<`
                    self.expect_punctuator(Punctuator::Divide)?; // `/`
                    if let Some(open_name) = expected_tag {
                        if self.is_punctuator(Punctuator::Greater) {
                            return Err(self.syntax_here(format!(
                                "JSX closing tag '</>' does not match opening tag '<{open_name}>'"
                            )));
                        }
                        let (close_name, close_span) = self.parse_jsx_element_name()?;
                        if close_name != open_name {
                            return Err(Error::syntax(
                                format!(
                                    "JSX closing tag '</{close_name}>' does not match opening tag '<{open_name}>'"
                                ),
                                close_span,
                            ));
                        }
                    } else if !self.is_punctuator(Punctuator::Greater) {
                        let (close_name, close_span) = self.parse_jsx_element_name()?;
                        return Err(Error::syntax(
                            format!(
                                "JSX closing tag '</{close_name}>' does not match opening fragment '<>'"
                            ),
                            close_span,
                        ));
                    }
                    if !self.is_punctuator(Punctuator::Greater) {
                        return Err(self.syntax_here("expecting '>' to close JSX closing tag"));
                    }
                    return Ok((children, self.current().span.end));
                }

                // Child JSX element or fragment starting at `less_pos`
                let _ = less_pos;
                let (child_id, child_end) = self.parse_jsx_node_inner()?;
                children.push(FrontEndJsxChild::Element(child_id));
                cursor = child_end;
                continue;
            }

            if self.is_punctuator(Punctuator::LeftBrace) {
                let brace_start = self.current().span.start;
                self.advance_expression_start()?; // `{`
                if self.is_punctuator(Punctuator::RightBrace) {
                    // Empty `{}` or `{/* comment */}`
                    cursor = self.current().span.end;
                    continue;
                }
                let is_spread = self.consume_punctuator(Punctuator::Ellipsis)?;
                let expr_start = self.current().span.start;
                let mark_expr_id = if self.ui_mode {
                    let eid = self.ui_meta.alloc_jsx_expr_id();
                    let mid = self.ui_meta.push_mark(UiMarkKind::JsxExprStart(eid));
                    self.emit(IrOp::UiMark(mid))?;
                    Some(eid)
                } else {
                    None
                };
                let op_start = self.current_ir().ops.len();
                let fn_start = self.functions.len();
                if is_spread {
                    self.parse_assignment_allow_in()?;
                } else {
                    self.parse_expression()?;
                }
                self.emit_instruction(Instruction::Drop)?;
                let op_end = self.current_ir().ops.len();
                let fn_end = self.functions.len();
                if let Some(eid) = mark_expr_id {
                    let mid = self.ui_meta.push_mark(UiMarkKind::JsxExprEnd(eid));
                    self.emit(IrOp::UiMark(mid))?;
                }
                let expr_end = self.current().span.start;
                if !self.is_punctuator(Punctuator::RightBrace) {
                    return Err(self.syntax_here("expecting '}' after JSX child expression"));
                }
                let brace_end = self.current().span.end;
                children.push(FrontEndJsxChild::Expr {
                    is_spread,
                    expr_span: Span::new(expr_start, expr_end),
                    ir_ops: op_start..op_end,
                    mark_expr_id,
                    child_functions: fn_start..fn_end,
                    span: Span::new(brace_start, brace_end),
                });
                cursor = brace_end;
                continue;
            }

            return Err(self.syntax_here("unexpected token in JSX children"));
        }
    }

    fn parse_jsx_ident_part(&mut self) -> Result<(String, Span), Error> {
        let start_span = self.current().span;
        let mut name = match self.current().kind {
            TokenKind::Identifier(id) => self.identifier_text(&id).into_owned(),
            TokenKind::Keyword(kw) => kw.as_str().to_owned(),
            _ => return Err(self.syntax_here("expecting JSX identifier")),
        };
        let mut end_pos = start_span.end;
        self.advance()?;
        // JSXIdentifier allows `-` inside identifier names (`data-id`, `my-element`) when adjacent!
        while self.is_punctuator(Punctuator::Minus)
            && self.current().span.start.byte_offset == end_pos.byte_offset
        {
            let minus_end = self.current().span.end;
            self.advance()?;
            name.push('-');
            end_pos = minus_end;
            if self.current().span.start.byte_offset == minus_end.byte_offset {
                match self.current().kind {
                    TokenKind::Identifier(id) => {
                        name.push_str(&self.identifier_text(&id));
                        end_pos = self.current().span.end;
                        self.advance()?;
                    }
                    TokenKind::Keyword(kw) => {
                        name.push_str(kw.as_str());
                        end_pos = self.current().span.end;
                        self.advance()?;
                    }
                    TokenKind::Number(num) => {
                        name.push_str(num.raw);
                        end_pos = self.current().span.end;
                        self.advance()?;
                    }
                    _ => break,
                }
            }
        }
        Ok((name, Span::new(start_span.start, end_pos)))
    }

    fn parse_jsx_element_name(&mut self) -> Result<(String, Span), Error> {
        let (mut name, first_span) = self.parse_jsx_ident_part()?;
        let mut end = first_span.end;
        if self.consume_punctuator(Punctuator::Colon)? {
            let (local, local_span) = self.parse_jsx_ident_part()?;
            name.push(':');
            name.push_str(&local);
            end = local_span.end;
            return Ok((name, Span::new(first_span.start, end)));
        }
        while self.consume_punctuator(Punctuator::Dot)? {
            let (part, part_span) = self.parse_jsx_ident_part()?;
            name.push('.');
            name.push_str(&part);
            end = part_span.end;
        }
        Ok((name, Span::new(first_span.start, end)))
    }

    fn parse_jsx_attribute_name(&mut self) -> Result<(String, Span), Error> {
        let (mut name, first_span) = self.parse_jsx_ident_part()?;
        let mut end = first_span.end;
        if self.consume_punctuator(Punctuator::Colon)? {
            let (local, local_span) = self.parse_jsx_ident_part()?;
            name.push(':');
            name.push_str(&local);
            end = local_span.end;
        }
        Ok((name, Span::new(first_span.start, end)))
    }
}
