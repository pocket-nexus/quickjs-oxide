//! Unified `Lexer`-backed tokenization, span/line-column diagnostics, and
//! structural scanners for the Perceus-UI TypeScript/TSX compiler.
//!
//! All lexical analysis delegates to QuickJS-Oxide's formal ECMAScript
//! [`crate::engine::compiler::lexer::Lexer`], eliminating byte-slicing UTF-8
//! panics, regex-literal corruption, and duplicated string/template/comment
//! scanners across the UI pipeline.

use oxide_core::{FxHashMap, FxHashSet};

use crate::engine::compiler::lexer::{
    Keyword, Lexer, LexerOptions, LexicalGoal, Punctuator, TemplatePartKind, TokenKind,
};

#[inline]
fn new_lexer(src: &str) -> Lexer<'_> {
    Lexer::with_options(src, LexerOptions::default())
}

// ---------------------------------------------------------------------------
// Source locations & UTF-8-safe diagnostics
// ---------------------------------------------------------------------------

/// Computes 1-based `(line, column)` for `byte_offset` in `src`, clamping to a
/// valid UTF-8 char boundary so diagnostics can never panic on multi-byte text.
pub(super) fn line_col_at(src: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = src.floor_char_boundary(byte_offset.min(src.len()));
    let mut line = 1usize;
    let mut col = 1usize;
    let mut chars = src[..clamped].chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            line += 1;
            col = 1;
        } else if ch == '\n' || ch == '\u{2028}' || ch == '\u{2029}' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Returns a UTF-8-safe preview slice starting at `byte_offset` of at most `max_bytes`.
pub(super) fn safe_preview(src: &str, byte_offset: usize, max_bytes: usize) -> &str {
    let start = src.floor_char_boundary(byte_offset.min(src.len()));
    let end = src.floor_char_boundary(start.saturating_add(max_bytes).min(src.len()));
    &src[start..end]
}

/// Formats an error message prefixed with `line:col: `.
pub(super) fn err_at(src: &str, byte_offset: usize, msg: impl std::fmt::Display) -> String {
    let (line, col) = line_col_at(src, byte_offset);
    format!("{line}:{col}: {msg}")
}

// ---------------------------------------------------------------------------
// Identifier helpers
// ---------------------------------------------------------------------------

#[inline]
pub(super) fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
pub(super) fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[inline]
pub(super) fn is_ident_start_char(ch: char) -> bool {
    if ch.is_ascii() {
        is_ident_start(ch as u8)
    } else {
        ch.is_alphabetic()
    }
}

#[inline]
pub(super) fn is_ident_continue_char(ch: char) -> bool {
    if ch.is_ascii() {
        is_ident_continue(ch as u8)
    } else {
        ch.is_alphanumeric() || ch == '\u{200C}' || ch == '\u{200D}'
    }
}

pub(super) fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    is_ident_start_char(first) && chars.all(is_ident_continue_char)
}

// ---------------------------------------------------------------------------
// Formal Lexer-backed token stream
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UiTokKind {
    Ident,
    PrivateIdent,
    Keyword(Keyword),
    Number,
    String,
    RegExp,
    TemplateNoSub,
    TemplateHead,
    TemplateExprEnd,
    TemplateMiddle,
    TemplateTail,
    Punct(Punctuator),
    RawAscii(u8),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct UiToken {
    pub kind: UiTokKind,
    pub start: usize,
    pub end: usize,
    pub line_terminator_before: bool,
}

impl UiToken {
    #[inline]
    pub(super) fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }

    #[inline]
    pub(super) fn is_punct(&self, p: Punctuator) -> bool {
        self.kind == UiTokKind::Punct(p)
    }

    #[inline]
    pub(super) fn is_word(&self, src: &str, word: &str) -> bool {
        matches!(self.kind, UiTokKind::Ident | UiTokKind::Keyword(_)) && self.text(src) == word
    }

    #[inline]
    pub(super) fn is_ident_or_kw(&self) -> bool {
        matches!(self.kind, UiTokKind::Ident | UiTokKind::Keyword(_))
    }
}

fn keyword_can_end_expr(kw: Keyword) -> bool {
    matches!(
        kw,
        Keyword::This | Keyword::True | Keyword::False | Keyword::Null | Keyword::Super
    )
}

fn peek_starts_jsx_self_close(src: &str, from: usize) -> bool {
    let mut p = from;
    let bytes = src.as_bytes();
    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
        p += 1;
    }
    p + 1 < bytes.len() && bytes[p] == b'/' && bytes[p + 1] == b'>'
}

/// Tokenizes `src` using QuickJS-Oxide's formal ECMAScript [`Lexer`], handling
/// regex literals, template literal interpolations, comments, strings, and full
/// Unicode identifiers with accurate 1-based line/column spans.
pub(super) fn tokenize_ui(src: &str) -> Result<Vec<UiToken>, String> {
    let mut lexer = new_lexer(src);
    let mut tokens = Vec::with_capacity(src.len() / 6 + 8);
    let mut template_brace_stack: Vec<usize> = Vec::new();
    let mut brace_depth = 0usize;
    let mut prev_can_end_expr = false;
    let mut prev_was_less = false;

    loop {
        let cur_offset = lexer.current_position().byte_offset;
        let goal =
            if !prev_was_less && !prev_can_end_expr && !peek_starts_jsx_self_close(src, cur_offset)
            {
                // Probe whether a slash here forms a valid RegExp literal; if not
                // (e.g. JSX closing/self-closing syntax), fall back to Div.
                let mut probe = lexer.clone();
                match probe.next_token_with_goal(LexicalGoal::RegExp) {
                    Ok(tok) if matches!(tok.kind, TokenKind::RegExp(_)) => LexicalGoal::RegExp,
                    _ => LexicalGoal::Div,
                }
            } else {
                LexicalGoal::Div
            };

        let tok = lexer
            .next_token_with_goal(goal)
            .map_err(|e| format!("{}:{}: {}", e.span.start.line, e.span.start.column, e))?;
        if matches!(tok.kind, TokenKind::Eof) {
            break;
        }

        // Check if this `}` closes an active template literal `${ ... }`.
        if matches!(tok.kind, TokenKind::Punctuator(Punctuator::RightBrace))
            && template_brace_stack.last() == Some(&brace_depth)
        {
            template_brace_stack.pop();
            tokens.push(UiToken {
                kind: UiTokKind::TemplateExprEnd,
                start: tok.span.start.byte_offset,
                end: tok.span.end.byte_offset,
                line_terminator_before: tok.line_terminator_before,
            });
            let cont = lexer
                .next_token_with_goal(LexicalGoal::TemplateContinuation)
                .map_err(|e| format!("{}:{}: {}", e.span.start.line, e.span.start.column, e))?;
            let (ckind, is_middle) = match cont.kind {
                TokenKind::Template(tp) => match tp.kind {
                    TemplatePartKind::Middle => (UiTokKind::TemplateMiddle, true),
                    TemplatePartKind::Tail => (UiTokKind::TemplateTail, false),
                    TemplatePartKind::Head => (UiTokKind::TemplateHead, true),
                    TemplatePartKind::NoSubstitution => (UiTokKind::TemplateNoSub, false),
                },
                _ => {
                    return Err(format!(
                        "{}:{}: expected template continuation",
                        cont.span.start.line, cont.span.start.column
                    ));
                }
            };
            tokens.push(UiToken {
                kind: ckind,
                start: cont.span.start.byte_offset,
                end: cont.span.end.byte_offset,
                line_terminator_before: cont.line_terminator_before,
            });
            if is_middle {
                template_brace_stack.push(brace_depth);
                prev_can_end_expr = false;
            } else {
                prev_can_end_expr = true;
            }
            prev_was_less = false;
            continue;
        }

        let kind = match tok.kind {
            TokenKind::Identifier(_) => UiTokKind::Ident,
            TokenKind::PrivateIdentifier(_) => UiTokKind::PrivateIdent,
            TokenKind::Keyword(kw) => UiTokKind::Keyword(kw),
            TokenKind::Number(_) => UiTokKind::Number,
            TokenKind::String(_) => UiTokKind::String,
            TokenKind::RegExp(_) => UiTokKind::RegExp,
            TokenKind::Template(tp) => match tp.kind {
                TemplatePartKind::NoSubstitution => UiTokKind::TemplateNoSub,
                TemplatePartKind::Head => UiTokKind::TemplateHead,
                TemplatePartKind::Middle => UiTokKind::TemplateMiddle,
                TemplatePartKind::Tail => UiTokKind::TemplateTail,
            },
            TokenKind::Punctuator(p) => UiTokKind::Punct(p),
            TokenKind::RawAscii(b) => UiTokKind::RawAscii(b),
            TokenKind::Eof => break,
        };

        match kind {
            UiTokKind::Punct(Punctuator::LeftBrace) => brace_depth += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => {
                brace_depth = brace_depth.saturating_sub(1);
            }
            UiTokKind::TemplateHead => {
                template_brace_stack.push(brace_depth);
            }
            _ => {}
        }

        prev_was_less = kind == UiTokKind::Punct(Punctuator::Less);
        prev_can_end_expr = match kind {
            UiTokKind::Ident
            | UiTokKind::PrivateIdent
            | UiTokKind::Number
            | UiTokKind::String
            | UiTokKind::RegExp
            | UiTokKind::TemplateNoSub
            | UiTokKind::TemplateTail => true,
            UiTokKind::Keyword(kw) => keyword_can_end_expr(kw),
            UiTokKind::Punct(
                Punctuator::RightParen
                | Punctuator::RightBracket
                | Punctuator::Increment
                | Punctuator::Decrement,
            ) => true,
            _ => false,
        };

        tokens.push(UiToken {
            kind,
            start: tok.span.start.byte_offset,
            end: tok.span.end.byte_offset,
            line_terminator_before: tok.line_terminator_before,
        });
    }

    Ok(tokens)
}

/// Advances past a string literal (`'...'`, `"..."`, `` `...${...}...` ``) or
/// comment (`//...`, `/*...*/`) starting at byte offset `pos`.
///
/// Uses QuickJS-Oxide's formal [`Lexer`] for strings and templates so multi-byte
/// UTF-8 escapes and nested template expressions are always handled cleanly.
pub(super) fn skip_string_or_comment(src: &str, pos: usize) -> Result<usize, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if pos >= len {
        return Ok(pos);
    }
    let ch = bytes[pos];
    if ch == b'"' || ch == b'\'' {
        let mut lex = new_lexer(&src[pos..]);
        let tok = lex
            .next_token()
            .map_err(|e| err_at(src, pos, format!("unterminated string literal ({e})")))?;
        return Ok(pos + tok.span.end.byte_offset);
    }
    if ch == b'`' {
        // Lex the full template literal (including nested `${ ... }`) via Lexer.
        let mut lex = new_lexer(&src[pos..]);
        let first = lex
            .next_token()
            .map_err(|e| err_at(src, pos, format!("unterminated template literal ({e})")))?;
        let TokenKind::Template(tp) = first.kind else {
            return Ok(pos + first.span.end.byte_offset);
        };
        if tp.kind == TemplatePartKind::NoSubstitution {
            return Ok(pos + first.span.end.byte_offset);
        }
        let mut depth = 0usize;
        let mut template_stack: Vec<usize> = vec![0];
        let mut prev_can_end_expr = false;
        let mut prev_was_less = false;
        while !template_stack.is_empty() {
            let cur = lex.current_position().byte_offset;
            let goal = if !prev_was_less
                && !prev_can_end_expr
                && !peek_starts_jsx_self_close(&src[pos..], cur)
            {
                let mut probe = lex.clone();
                match probe.next_token_with_goal(LexicalGoal::RegExp) {
                    Ok(t) if matches!(t.kind, TokenKind::RegExp(_)) => LexicalGoal::RegExp,
                    _ => LexicalGoal::Div,
                }
            } else {
                LexicalGoal::Div
            };
            let t = lex
                .next_token_with_goal(goal)
                .map_err(|e| err_at(src, pos, format!("unterminated template literal ({e})")))?;
            if matches!(t.kind, TokenKind::Eof) {
                return Err(err_at(src, pos, "unterminated template literal"));
            }
            if matches!(t.kind, TokenKind::Punctuator(Punctuator::RightBrace))
                && template_stack.last() == Some(&depth)
            {
                template_stack.pop();
                let cont = lex
                    .next_token_with_goal(LexicalGoal::TemplateContinuation)
                    .map_err(|e| {
                        err_at(src, pos, format!("unterminated template literal ({e})"))
                    })?;
                if let TokenKind::Template(ctp) = cont.kind {
                    if ctp.kind == TemplatePartKind::Middle {
                        template_stack.push(depth);
                        prev_can_end_expr = false;
                    } else {
                        prev_can_end_expr = true;
                    }
                    prev_was_less = false;
                    if template_stack.is_empty() {
                        return Ok(pos + cont.span.end.byte_offset);
                    }
                } else {
                    return Err(err_at(src, pos, "unterminated template literal"));
                }
                continue;
            }
            match t.kind {
                TokenKind::Punctuator(Punctuator::LeftBrace) => depth += 1,
                TokenKind::Punctuator(Punctuator::RightBrace) => depth = depth.saturating_sub(1),
                TokenKind::Template(ttp) if ttp.kind == TemplatePartKind::Head => {
                    template_stack.push(depth);
                }
                _ => {}
            }
            prev_was_less = matches!(t.kind, TokenKind::Punctuator(Punctuator::Less));
            prev_can_end_expr = matches!(
                t.kind,
                TokenKind::Identifier(_)
                    | TokenKind::PrivateIdentifier(_)
                    | TokenKind::Number(_)
                    | TokenKind::String(_)
                    | TokenKind::RegExp(_)
                    | TokenKind::Punctuator(
                        Punctuator::RightParen
                            | Punctuator::RightBracket
                            | Punctuator::Increment
                            | Punctuator::Decrement
                    )
            ) || matches!(t.kind, TokenKind::Keyword(kw) if keyword_can_end_expr(kw))
                || matches!(
                    t.kind,
                    TokenKind::Template(ttp)
                        if matches!(
                            ttp.kind,
                            TemplatePartKind::NoSubstitution | TemplatePartKind::Tail
                        )
                );
        }
        return Ok(pos + lex.current_position().byte_offset);
    }
    if ch == b'/' && pos + 1 < len && bytes[pos + 1] == b'/' {
        let mut p = pos + 2;
        while p < len && bytes[p] != b'\n' && bytes[p] != b'\r' {
            p += 1;
        }
        return Ok(p);
    }
    if ch == b'/' && pos + 1 < len && bytes[pos + 1] == b'*' {
        let mut p = pos + 2;
        while p + 1 < len && !(bytes[p] == b'*' && bytes[p + 1] == b'/') {
            p += 1;
        }
        return if p + 1 < len {
            Ok(p + 2)
        } else {
            Err(err_at(src, pos, "unterminated block comment"))
        };
    }
    Ok(pos)
}

/// Finds the matching closing delimiter (`close_ch`) for `open_ch` at `open_pos`
/// by lexing incrementally with the formal [`Lexer`] and stopping as soon as
/// depth reaches 0 (O(span) time, never fails on trailing tokens such as a
/// closing template backtick or JSX closing tag).
pub(super) fn find_matching_delim(
    src: &str,
    open_pos: usize,
    open_ch: u8,
    close_ch: u8,
) -> Result<usize, String> {
    let bytes = src.as_bytes();
    if open_pos >= bytes.len() || bytes[open_pos] != open_ch {
        return Err(err_at(
            src,
            open_pos,
            format!("expected '{}'", char::from(open_ch)),
        ));
    }
    let slice = &src[open_pos..];
    let mut lexer = new_lexer(slice);
    let mut template_brace_stack: Vec<usize> = Vec::new();
    let mut brace_depth = 0usize;
    let mut prev_can_end_expr = false;
    let mut prev_was_less = false;
    let mut depth = 0usize;

    let is_angle = open_ch == b'<' && close_ch == b'>';
    let (open_p, close_p) = match (open_ch, close_ch) {
        (b'(', b')') => (Punctuator::LeftParen, Punctuator::RightParen),
        (b'{', b'}') => (Punctuator::LeftBrace, Punctuator::RightBrace),
        (b'[', b']') => (Punctuator::LeftBracket, Punctuator::RightBracket),
        (b'<', b'>') => (Punctuator::Less, Punctuator::Greater),
        _ => {
            return Err(err_at(
                src,
                open_pos,
                format!("unsupported delimiter '{}'", char::from(open_ch)),
            ));
        }
    };

    loop {
        let cur_offset = lexer.current_position().byte_offset;
        let goal = if !prev_was_less
            && !prev_can_end_expr
            && !peek_starts_jsx_self_close(slice, cur_offset)
        {
            let mut probe = lexer.clone();
            match probe.next_token_with_goal(LexicalGoal::RegExp) {
                Ok(tok) if matches!(tok.kind, TokenKind::RegExp(_)) => LexicalGoal::RegExp,
                _ => LexicalGoal::Div,
            }
        } else {
            LexicalGoal::Div
        };

        let tok = lexer
            .next_token_with_goal(goal)
            .map_err(|e| err_at(src, open_pos + e.span.start.byte_offset, e))?;
        if matches!(tok.kind, TokenKind::Eof) {
            break;
        }

        // If `}` closes an active nested template `${ ... }`, resume template continuation
        // without counting it as an outer `}` delimiter.
        if matches!(tok.kind, TokenKind::Punctuator(Punctuator::RightBrace))
            && template_brace_stack.last() == Some(&brace_depth)
        {
            template_brace_stack.pop();
            let cont = lexer
                .next_token_with_goal(LexicalGoal::TemplateContinuation)
                .map_err(|e| err_at(src, open_pos + e.span.start.byte_offset, e))?;
            if let TokenKind::Template(tp) = cont.kind {
                if tp.kind == TemplatePartKind::Middle {
                    template_brace_stack.push(brace_depth);
                    prev_can_end_expr = false;
                } else {
                    prev_can_end_expr = true;
                }
            } else {
                prev_can_end_expr = true;
            }
            prev_was_less = false;
            continue;
        }

        if is_angle {
            match tok.kind {
                TokenKind::Punctuator(Punctuator::Less) => depth += 1,
                TokenKind::Punctuator(Punctuator::ShiftLeft) => depth += 2,
                TokenKind::Punctuator(Punctuator::Greater | Punctuator::GreaterEqual) => {
                    if depth <= 1 {
                        return Ok(open_pos + tok.span.start.byte_offset);
                    }
                    depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::ShiftRight) => {
                    if depth <= 2 {
                        return Ok(open_pos + tok.span.start.byte_offset + depth.saturating_sub(1));
                    }
                    depth -= 2;
                }
                TokenKind::Punctuator(Punctuator::UnsignedShiftRight) => {
                    if depth <= 3 {
                        return Ok(open_pos + tok.span.start.byte_offset + depth.saturating_sub(1));
                    }
                    depth -= 3;
                }
                // Ignore `=>` inside `<T extends () => void>`
                TokenKind::Punctuator(Punctuator::Arrow) => {}
                _ => {}
            }
        } else if let TokenKind::Punctuator(p) = tok.kind {
            if p == open_p {
                depth += 1;
            } else if p == close_p {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(open_pos + tok.span.start.byte_offset);
                }
            }
        }

        match tok.kind {
            TokenKind::Punctuator(Punctuator::LeftBrace) => brace_depth += 1,
            TokenKind::Punctuator(Punctuator::RightBrace) => {
                brace_depth = brace_depth.saturating_sub(1);
            }
            TokenKind::Template(tp) if tp.kind == TemplatePartKind::Head => {
                template_brace_stack.push(brace_depth);
            }
            _ => {}
        }

        prev_was_less = matches!(tok.kind, TokenKind::Punctuator(Punctuator::Less));
        prev_can_end_expr = matches!(
            tok.kind,
            TokenKind::Identifier(_)
                | TokenKind::PrivateIdentifier(_)
                | TokenKind::Number(_)
                | TokenKind::String(_)
                | TokenKind::RegExp(_)
                | TokenKind::Punctuator(
                    Punctuator::RightParen
                        | Punctuator::RightBracket
                        | Punctuator::Increment
                        | Punctuator::Decrement
                )
        ) || matches!(tok.kind, TokenKind::Keyword(kw) if keyword_can_end_expr(kw))
            || matches!(
                tok.kind,
                TokenKind::Template(tp)
                    if matches!(
                        tp.kind,
                        TemplatePartKind::NoSubstitution | TemplatePartKind::Tail
                    )
            );
    }

    Err(err_at(
        src,
        open_pos,
        format!("unclosed '{}'", char::from(open_ch)),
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

/// Token-level lookahead to distinguish TypeScript generic angle brackets
/// (`foo<Map<string, number>>(x)`, `a: Record<string, number>`) from binary
/// comparison operators (`s.count < 10 && "red"`, `a < b ? 1 : 2`).
///
/// Returns `Some(closing_tok_idx)` when `tokens[lt_idx]` is a genuine `<...>`
/// type argument/parameter list.
pub(super) fn match_generic_angle_tokens(tokens: &[UiToken], lt_idx: usize) -> Option<usize> {
    if !tokens
        .get(lt_idx)
        .is_some_and(|t| t.is_punct(Punctuator::Less))
    {
        return None;
    }
    // Must be preceded by an identifier, keyword, `:`, `>`, or `,` (or be at index 0 for generic arrow `<T>(...) => ...`).
    if lt_idx > 0 {
        let prev = tokens[lt_idx - 1].kind;
        let ok_prev = matches!(
            prev,
            UiTokKind::Ident
                | UiTokKind::Keyword(_)
                | UiTokKind::Punct(
                    Punctuator::Colon
                        | Punctuator::Greater
                        | Punctuator::Comma
                        | Punctuator::LeftParen
                        | Punctuator::Equal
                        | Punctuator::Arrow
                )
        );
        if !ok_prev {
            return None;
        }
    }

    let mut depth = 1usize;
    let mut par = 0usize;
    let mut br = 0usize;
    let mut bk = 0usize;
    let mut i = lt_idx + 1;
    while i < tokens.len() {
        let tk = tokens[i].kind;
        if par == 0 && br == 0 && bk == 0 {
            match tk {
                UiTokKind::Punct(Punctuator::Less) => {
                    depth += 1;
                    i += 1;
                    continue;
                }
                UiTokKind::Punct(Punctuator::Greater | Punctuator::GreaterEqual) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(i);
                    }
                    i += 1;
                    continue;
                }
                UiTokKind::Punct(Punctuator::ShiftRight) => {
                    if depth <= 2 {
                        return Some(i);
                    }
                    depth -= 2;
                    i += 1;
                    continue;
                }
                UiTokKind::Punct(Punctuator::UnsignedShiftRight) => {
                    if depth <= 3 {
                        return Some(i);
                    }
                    depth -= 3;
                    i += 1;
                    continue;
                }
                // Binary/logical/statement operators cannot appear at top level of a TS type argument list.
                UiTokKind::Punct(
                    Punctuator::LogicalAnd
                    | Punctuator::LogicalOr
                    | Punctuator::NullishCoalesce
                    | Punctuator::EqualEqual
                    | Punctuator::StrictEqual
                    | Punctuator::NotEqual
                    | Punctuator::StrictNotEqual
                    | Punctuator::LessEqual
                    | Punctuator::Plus
                    | Punctuator::Minus
                    | Punctuator::Multiply
                    | Punctuator::Divide
                    | Punctuator::Remainder
                    | Punctuator::Exponent
                    | Punctuator::ShiftLeft
                    | Punctuator::PlusAssign
                    | Punctuator::MinusAssign
                    | Punctuator::MultiplyAssign
                    | Punctuator::DivideAssign
                    | Punctuator::Semicolon,
                ) => return None,
                _ => {}
            }
        }
        match tk {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => {
                if par == 0 {
                    return None;
                }
                par -= 1;
            }
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => {
                if br == 0 {
                    return None;
                }
                br -= 1;
            }
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => {
                if bk == 0 {
                    return None;
                }
                bk -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits a comma-separated list at depth 0 (ignoring commas inside `()`, `{}`,
/// `[]`, and genuine TS `<...>` generic type lists, while NEVER confusing `<`
/// comparison operators like `s.count < 10 && "red"` with generics).
pub(super) fn split_top_level_args(src: &str) -> Result<Vec<String>, String> {
    let tokens = tokenize_ui(src)?;
    let mut out = Vec::new();
    let mut seg_start = 0usize;
    let mut par = 0i32;
    let mut br = 0i32;
    let mut bk = 0i32;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        match tok.kind {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => par = (par - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => br = (br - 1).max(0),
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => bk = (bk - 1).max(0),
            UiTokKind::Punct(Punctuator::Less) if par == 0 && br == 0 && bk == 0 => {
                if let Some(close_idx) = match_generic_angle_tokens(&tokens, i) {
                    // Only treat as generic if followed by call/delimiter/type punctuation or EOF.
                    let after_ok = matches!(
                        tokens.get(close_idx + 1).map(|t| t.kind),
                        None | Some(
                            UiTokKind::Punct(
                                Punctuator::LeftParen
                                    | Punctuator::Comma
                                    | Punctuator::RightParen
                                    | Punctuator::RightBrace
                                    | Punctuator::RightBracket
                                    | Punctuator::Equal
                                    | Punctuator::Colon
                                    | Punctuator::Semicolon
                                    | Punctuator::Arrow
                                    | Punctuator::LeftBracket
                                    | Punctuator::BitOr
                                    | Punctuator::BitAnd
                                    | Punctuator::Dot,
                            ) | UiTokKind::TemplateNoSub
                                | UiTokKind::TemplateHead
                        )
                    );
                    if after_ok {
                        i = close_idx + 1;
                        continue;
                    }
                }
            }
            UiTokKind::Punct(Punctuator::Comma) if par == 0 && br == 0 && bk == 0 => {
                let seg = src[seg_start..tok.start].trim();
                if !seg.is_empty() {
                    out.push(seg.to_owned());
                }
                seg_start = tok.end;
            }
            _ => {}
        }
        i += 1;
    }

    let tail = src[seg_start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_owned());
    }
    Ok(out)
}

pub(super) fn is_single_string_literal(expr: &str) -> bool {
    let Ok(tokens) = tokenize_ui(expr.trim()) else {
        return false;
    };
    tokens.len() == 1 && tokens[0].kind == UiTokKind::String
}

/// Decodes a JavaScript/TypeScript string literal using QuickJS-Oxide's formal
/// [`Lexer::decode_string_literal`], supporting `\uXXXX`, `\u{...}`, `\xXX`,
/// `\0`, line continuations, and UTF-16 surrogate pairs.
pub(super) fn unquote_string_literal(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err(format!("invalid string literal: {raw}"));
    }
    let mut lex = new_lexer(trimmed);
    let tok = lex
        .next_token()
        .map_err(|e| format!("invalid string literal `{raw}`: {e}"))?;
    if !matches!(tok.kind, TokenKind::String(_)) {
        return Err(format!("invalid string literal: {raw}"));
    }
    let js_str = lex
        .decode_string_literal(tok.span.start)
        .map_err(|e| format!("invalid string literal `{raw}`: {e}"))?;
    Ok(String::from_utf16_lossy(&js_str.utf16))
}

// ---------------------------------------------------------------------------
// Function parameter & top-level declaration scanners
// ---------------------------------------------------------------------------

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
        let tokens = tokenize_ui(&part)?;
        let mut par = 0i32;
        let mut br = 0i32;
        let mut bk = 0i32;
        let mut colon_pos: Option<usize> = None;
        let mut eq_pos: Option<usize> = None;

        let mut i = 0usize;
        while i < tokens.len() {
            let tok = tokens[i];
            match tok.kind {
                UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
                UiTokKind::Punct(Punctuator::RightParen) => par = (par - 1).max(0),
                UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
                UiTokKind::Punct(Punctuator::RightBrace) => br = (br - 1).max(0),
                UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
                UiTokKind::Punct(Punctuator::RightBracket) => bk = (bk - 1).max(0),
                UiTokKind::Punct(Punctuator::Less) if par == 0 && br == 0 && bk == 0 => {
                    if colon_pos.is_some()
                        && let Some(close_idx) = match_generic_angle_tokens(&tokens, i)
                    {
                        i = close_idx + 1;
                        continue;
                    }
                }
                UiTokKind::Punct(Punctuator::Colon)
                    if par == 0
                        && br == 0
                        && bk == 0
                        && colon_pos.is_none()
                        && eq_pos.is_none() =>
                {
                    colon_pos = Some(tok.start);
                }
                UiTokKind::Punct(Punctuator::Equal)
                    if par == 0 && br == 0 && bk == 0 && eq_pos.is_none() =>
                {
                    eq_pos = Some(tok.start);
                    break;
                }
                _ => {}
            }
            i += 1;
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

#[derive(Clone, Debug)]
pub(super) struct TopLevelFn {
    pub fn_start: usize,
    pub fn_name: String,
    pub params_str: String,
    pub return_type: Option<String>,
    pub body_open: usize,
    pub body_close: usize,
}

/// Scans top-level function declarations (`[export] [async] function[*] name<...>(...): Ret { ... }`)
/// using the formal [`Lexer`] token stream.
///
/// Correctly handles object return types (`function f(): { a: number } { ... }`),
/// function types inside generics (`function f<T extends () => void>(...)`),
/// Unicode identifiers, and regex literals inside function bodies.
pub(super) fn scan_top_level_functions(src: &str) -> Result<Vec<TopLevelFn>, String> {
    let tokens = tokenize_ui(src)?;
    let mut results = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.is_punct(Punctuator::LeftBrace) {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if tok.is_punct(Punctuator::RightBrace) {
            brace_depth = brace_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        if brace_depth == 0 {
            let fn_start = tok.start;
            let mut cur = i;
            if tokens[cur].kind == UiTokKind::Keyword(Keyword::Export) {
                cur += 1;
                if cur < tokens.len() && tokens[cur].kind == UiTokKind::Keyword(Keyword::Default) {
                    cur += 1;
                }
            }
            if cur < tokens.len() && tokens[cur].is_word(src, "async") {
                cur += 1;
            }
            if cur < tokens.len() && tokens[cur].kind == UiTokKind::Keyword(Keyword::Function) {
                cur += 1;
                if cur < tokens.len() && tokens[cur].is_punct(Punctuator::Multiply) {
                    cur += 1;
                }
                if cur < tokens.len() && tokens[cur].kind == UiTokKind::Ident {
                    let fn_name = tokens[cur].text(src).to_owned();
                    cur += 1;
                    // Optional generic type parameters `<T extends () => void>`
                    if cur < tokens.len() && tokens[cur].is_punct(Punctuator::Less) {
                        if let Some(close_gen) = match_generic_angle_tokens(&tokens, cur) {
                            cur = close_gen + 1;
                        } else {
                            let close_pos =
                                find_matching_delim(src, tokens[cur].start, b'<', b'>')?;
                            while cur < tokens.len() && tokens[cur].start <= close_pos {
                                cur += 1;
                            }
                        }
                    }
                    if cur < tokens.len() && tokens[cur].is_punct(Punctuator::LeftParen) {
                        let open_paren = tokens[cur].start;
                        // Find matching `)` in token stream
                        let mut pdepth = 1usize;
                        let mut p_idx = cur + 1;
                        while p_idx < tokens.len() && pdepth > 0 {
                            if tokens[p_idx].is_punct(Punctuator::LeftParen) {
                                pdepth += 1;
                            } else if tokens[p_idx].is_punct(Punctuator::RightParen) {
                                pdepth -= 1;
                                if pdepth == 0 {
                                    break;
                                }
                            }
                            p_idx += 1;
                        }
                        if p_idx < tokens.len() && pdepth == 0 {
                            let close_paren = tokens[p_idx].start;
                            let params_str = src[open_paren + 1..close_paren].to_owned();
                            let mut q = p_idx + 1;
                            // Optional return type annotation `: RetType` (which may contain `{ ... }` object types!)
                            let mut return_type = None;
                            if q < tokens.len() && tokens[q].is_punct(Punctuator::Colon) {
                                let ret_start = tokens[q].end;
                                q += 1;
                                // Advance through the return type until the function body `{` (or `;` for overload).
                                // A `{` inside a return type (e.g. `: { a: number } { ... }`) is followed by another `{`
                                // or type combinator (`|`, `&`, `[`, `;`) after its matching `}`.
                                let mut par = 0usize;
                                let mut bk = 0usize;
                                while q < tokens.len() {
                                    let qt = tokens[q];
                                    if qt.is_punct(Punctuator::LeftParen) {
                                        par += 1;
                                    } else if qt.is_punct(Punctuator::RightParen) {
                                        par = par.saturating_sub(1);
                                    } else if qt.is_punct(Punctuator::LeftBracket) {
                                        bk += 1;
                                    } else if qt.is_punct(Punctuator::RightBracket) {
                                        bk = bk.saturating_sub(1);
                                    } else if qt.is_punct(Punctuator::Less) && par == 0 && bk == 0 {
                                        if let Some(cg) = match_generic_angle_tokens(&tokens, q) {
                                            q = cg + 1;
                                            continue;
                                        }
                                    } else if qt.is_punct(Punctuator::Semicolon)
                                        && par == 0
                                        && bk == 0
                                    {
                                        break;
                                    } else if qt.is_punct(Punctuator::LeftBrace)
                                        && par == 0
                                        && bk == 0
                                    {
                                        // Check if this `{` is an object return type followed by another `{` or `|`/`&`/`[`!
                                        if let Some(close_b) = find_matching_brace_token(&tokens, q)
                                        {
                                            let after = tokens.get(close_b + 1).map(|t| t.kind);
                                            if matches!(
                                                after,
                                                Some(UiTokKind::Punct(
                                                    Punctuator::LeftBrace
                                                        | Punctuator::BitOr
                                                        | Punctuator::BitAnd
                                                        | Punctuator::LeftBracket
                                                        | Punctuator::Semicolon
                                                ))
                                            ) {
                                                q = close_b + 1;
                                                continue;
                                            }
                                        }
                                        let ret_txt = src[ret_start..qt.start].trim();
                                        if !ret_txt.is_empty() {
                                            return_type = Some(ret_txt.to_owned());
                                        }
                                        break;
                                    }
                                    q += 1;
                                }
                            }
                            if q < tokens.len() && tokens[q].is_punct(Punctuator::LeftBrace) {
                                let body_open = tokens[q].start;
                                let Some(body_close_idx) = find_matching_brace_token(&tokens, q)
                                else {
                                    return Err(err_at(
                                        src,
                                        body_open,
                                        format!("unclosed function body for `{fn_name}`"),
                                    ));
                                };
                                let body_close = tokens[body_close_idx].start;
                                results.push(TopLevelFn {
                                    fn_start,
                                    fn_name,
                                    params_str,
                                    return_type,
                                    body_open,
                                    body_close,
                                });
                                i = body_close_idx + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }

    Ok(results)
}

fn find_matching_brace_token(tokens: &[UiToken], open_idx: usize) -> Option<usize> {
    if !tokens
        .get(open_idx)
        .is_some_and(|t| t.is_punct(Punctuator::LeftBrace))
    {
        return None;
    }
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.is_punct(Punctuator::LeftBrace) {
            depth += 1;
        } else if tok.is_punct(Punctuator::RightBrace) {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

/// Scans `interface Name [extends Base1, Base2] { field: Type; ... }` and
/// object `type Name = { field: Type; ... }` declarations using the formal
/// [`Lexer`] token stream.
pub(super) fn scan_interfaces(
    src: &str,
    out: &mut FxHashMap<String, Vec<(String, String)>>,
) -> Result<(), String> {
    let tokens = tokenize_ui(src)?;
    struct PendingInterfaceExtends {
        name: String,
        parents: Vec<String>,
        own_fields: Vec<(String, String)>,
    }
    let mut pending_extends: Vec<PendingInterfaceExtends> = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.is_punct(Punctuator::LeftBrace) {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if tok.is_punct(Punctuator::RightBrace) {
            brace_depth = brace_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        if brace_depth == 0
            && tok.is_word(src, "interface")
            && i + 1 < tokens.len()
            && tokens[i + 1].kind == UiTokKind::Ident
            && !tokens[i + 1].line_terminator_before
        {
            let iface_name = tokens[i + 1].text(src).to_owned();
            let mut q = i + 2;
            // Skip optional `<...>`
            if q < tokens.len()
                && tokens[q].is_punct(Punctuator::Less)
                && let Some(cg) = match_generic_angle_tokens(&tokens, q)
            {
                q = cg + 1;
            }
            // Optional `extends Base1, Base2`
            let mut bases = Vec::new();
            if q < tokens.len() && tokens[q].kind == UiTokKind::Keyword(Keyword::Extends) {
                q += 1;
                while q < tokens.len()
                    && !tokens[q].is_punct(Punctuator::LeftBrace)
                    && !tokens[q].is_punct(Punctuator::Semicolon)
                {
                    if tokens[q].kind == UiTokKind::Ident {
                        bases.push(tokens[q].text(src).to_owned());
                    }
                    q += 1;
                    if q < tokens.len()
                        && tokens[q].is_punct(Punctuator::Less)
                        && let Some(cg) = match_generic_angle_tokens(&tokens, q)
                    {
                        q = cg + 1;
                    }
                    if q < tokens.len() && tokens[q].is_punct(Punctuator::Comma) {
                        q += 1;
                    }
                }
            }
            if q < tokens.len()
                && tokens[q].is_punct(Punctuator::LeftBrace)
                && let Some(close_idx) = find_matching_brace_token(&tokens, q)
            {
                let fields = parse_interface_fields_tokens(src, &tokens[q + 1..close_idx]);
                if bases.is_empty() {
                    out.insert(iface_name, fields);
                } else {
                    pending_extends.push(PendingInterfaceExtends {
                        name: iface_name,
                        parents: bases,
                        own_fields: fields,
                    });
                }
                i = close_idx + 1;
                continue;
            }
        }

        // Also recognize `type Name = { field: Type; ... }` object aliases!
        if brace_depth == 0
            && tok.is_word(src, "type")
            && i + 2 < tokens.len()
            && tokens[i + 1].kind == UiTokKind::Ident
            && !tokens[i + 1].line_terminator_before
        {
            let alias_name = tokens[i + 1].text(src).to_owned();
            let mut q = i + 2;
            if q < tokens.len()
                && tokens[q].is_punct(Punctuator::Less)
                && let Some(cg) = match_generic_angle_tokens(&tokens, q)
            {
                q = cg + 1;
            }
            if q + 1 < tokens.len()
                && tokens[q].is_punct(Punctuator::Equal)
                && tokens[q + 1].is_punct(Punctuator::LeftBrace)
                && let Some(close_idx) = find_matching_brace_token(&tokens, q + 1)
            {
                // Only register pure object type aliases (not `type A = { ... } | { ... }` unions).
                let after = tokens.get(close_idx + 1);
                let is_pure_obj = match after {
                    None => true,
                    Some(t) => {
                        t.line_terminator_before
                            || t.is_punct(Punctuator::Semicolon)
                            || !matches!(
                                t.kind,
                                UiTokKind::Punct(Punctuator::BitOr | Punctuator::BitAnd)
                            )
                    }
                };
                if is_pure_obj {
                    let fields = parse_interface_fields_tokens(src, &tokens[q + 2..close_idx]);
                    if !fields.is_empty() {
                        out.entry(alias_name).or_insert(fields);
                    }
                }
                i = close_idx + 1;
                continue;
            }
        }

        i += 1;
    }

    // Resolve `interface Child extends Base` chains (bounded passes for DAGs).
    for _ in 0..8 {
        if pending_extends.is_empty() {
            break;
        }
        let mut remaining = Vec::new();
        let mut progressed = false;
        for item in pending_extends {
            if item.parents.iter().all(|b| out.contains_key(b)) {
                let mut merged: Vec<(String, String)> = Vec::new();
                for b in &item.parents {
                    if let Some(bf) = out.get(b) {
                        for (k, v) in bf {
                            if let Some(existing) = merged.iter_mut().find(|(ek, _)| ek == k) {
                                existing.1 = v.clone();
                            } else {
                                merged.push((k.clone(), v.clone()));
                            }
                        }
                    }
                }
                for (k, v) in item.own_fields {
                    if let Some(existing) = merged.iter_mut().find(|(ek, _)| *ek == k) {
                        existing.1 = v;
                    } else {
                        merged.push((k, v));
                    }
                }
                out.insert(item.name, merged);
                progressed = true;
            } else {
                remaining.push(item);
            }
        }
        pending_extends = remaining;
        if !progressed {
            // Insert remaining with best-effort base resolution
            for item in pending_extends {
                let mut merged = Vec::new();
                for b in &item.parents {
                    if let Some(bf) = out.get(b) {
                        merged.extend(bf.iter().cloned());
                    }
                }
                merged.extend(item.own_fields);
                out.insert(item.name, merged);
            }
            break;
        }
    }

    Ok(())
}

fn parse_interface_fields_tokens(src: &str, body_tokens: &[UiToken]) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let mut i = 0usize;
    let n = body_tokens.len();

    while i < n {
        if body_tokens[i].is_punct(Punctuator::Semicolon)
            || body_tokens[i].is_punct(Punctuator::Comma)
        {
            i += 1;
            continue;
        }
        // Optional `readonly` modifier
        if body_tokens[i].is_word(src, "readonly")
            && i + 1 < n
            && !body_tokens[i + 1].is_punct(Punctuator::Colon)
            && !body_tokens[i + 1].is_punct(Punctuator::Question)
        {
            i += 1;
        }
        if i >= n {
            break;
        }
        let field_tok = body_tokens[i];
        let fname = if field_tok.is_ident_or_kw() {
            field_tok.text(src).to_owned()
        } else {
            // Skip index signature `[key: string]: T;` or unknown member until `;` / `,` / newline
            i = skip_interface_member(body_tokens, i);
            continue;
        };
        i += 1;
        if i < n && body_tokens[i].is_punct(Punctuator::Question) {
            i += 1;
        }
        if i >= n || !body_tokens[i].is_punct(Punctuator::Colon) {
            i = skip_interface_member(body_tokens, i);
            continue;
        }
        i += 1; // consume `:`
        let ty_start_idx = i;
        let mut par = 0usize;
        let mut br = 0usize;
        let mut bk = 0usize;
        let mut ty_end_byte = body_tokens.get(ty_start_idx).map_or(0, |t| t.start);
        while i < n {
            let t = body_tokens[i];
            if par == 0 && br == 0 && bk == 0 {
                if t.is_punct(Punctuator::Semicolon) || t.is_punct(Punctuator::Comma) {
                    i += 1;
                    break;
                }
                // Newline starting the next property (`ident [?] :` or `readonly ident`)
                if i > ty_start_idx && t.line_terminator_before {
                    let starts_next_prop = (t.is_word(src, "readonly")
                        && i + 1 < n
                        && body_tokens[i + 1].is_ident_or_kw())
                        || (t.is_ident_or_kw()
                            && ((i + 1 < n
                                && (body_tokens[i + 1].is_punct(Punctuator::Colon)
                                    || body_tokens[i + 1].is_punct(Punctuator::Question)))
                                || (i + 1 < n
                                    && body_tokens[i + 1].is_punct(Punctuator::LeftParen))));
                    if starts_next_prop {
                        break;
                    }
                }
                if t.is_punct(Punctuator::Less)
                    && let Some(cg) = match_generic_angle_tokens(body_tokens, i)
                {
                    ty_end_byte = body_tokens[cg].end;
                    i = cg + 1;
                    continue;
                }
            }
            match t.kind {
                UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
                UiTokKind::Punct(Punctuator::RightParen) => par = par.saturating_sub(1),
                UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
                UiTokKind::Punct(Punctuator::RightBrace) => br = br.saturating_sub(1),
                UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
                UiTokKind::Punct(Punctuator::RightBracket) => bk = bk.saturating_sub(1),
                _ => {}
            }
            ty_end_byte = t.end;
            i += 1;
        }
        if ty_start_idx < n && ty_end_byte > body_tokens[ty_start_idx].start {
            let ftype = src[body_tokens[ty_start_idx].start..ty_end_byte].trim();
            if is_valid_ident(&fname) && !ftype.is_empty() {
                fields.push((fname, ftype.to_owned()));
            }
        }
    }

    fields
}

fn skip_interface_member(tokens: &[UiToken], mut i: usize) -> usize {
    let mut par = 0usize;
    let mut br = 0usize;
    let mut bk = 0usize;
    let start_i = i;
    while i < tokens.len() {
        let t = tokens[i];
        if par == 0 && br == 0 && bk == 0 {
            if t.is_punct(Punctuator::Semicolon) || t.is_punct(Punctuator::Comma) {
                return i + 1;
            }
            if i > start_i && t.line_terminator_before {
                return i;
            }
        }
        match t.kind {
            UiTokKind::Punct(Punctuator::LeftParen) => par += 1,
            UiTokKind::Punct(Punctuator::RightParen) => par = par.saturating_sub(1),
            UiTokKind::Punct(Punctuator::LeftBrace) => br += 1,
            UiTokKind::Punct(Punctuator::RightBrace) => br = br.saturating_sub(1),
            UiTokKind::Punct(Punctuator::LeftBracket) => bk += 1,
            UiTokKind::Punct(Punctuator::RightBracket) => bk = bk.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    i
}

// ---------------------------------------------------------------------------
// Identifier reference & local binding scanners (Lexer-backed)
// ---------------------------------------------------------------------------

/// Checks whether `expr` references any identifier in `candidates`
/// (ignoring `.prop` member accesses, `{ prop: ... }` object keys, strings,
/// comments, and regex literals, while scanning inside `${...}` templates).
pub(super) fn expr_references_any(expr: &str, candidates: &[String]) -> bool {
    if candidates.is_empty() {
        return false;
    }
    let set: FxHashSet<&str> = candidates.iter().map(String::as_str).collect();
    !collect_referenced_from_set(expr, &set).is_empty()
}

/// Returns the ordered list of identifiers from `candidates` referenced as
/// value bindings in `expr`.
pub(super) fn collect_referenced_candidates(expr: &str, candidates: &[String]) -> Vec<String> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let set: FxHashSet<&str> = candidates.iter().map(String::as_str).collect();
    collect_referenced_from_set(expr, &set)
}

fn collect_referenced_from_set(expr: &str, set: &FxHashSet<&str>) -> Vec<String> {
    let Ok(tokens) = tokenize_ui(expr) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut seen = FxHashSet::default();

    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != UiTokKind::Ident {
            continue;
        }
        let word = tok.text(expr);
        if !set.contains(word) {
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
        if !is_member_prop && !is_obj_key && seen.insert(word.to_owned()) {
            found.push(word.to_owned());
        }
    }
    found
}

/// Extracts local `const` / `let` / `var` variable names declared inside `body_prefix`.
pub(super) fn extract_local_names(body_prefix: &str) -> Vec<String> {
    let Ok(tokens) = tokenize_ui(body_prefix) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i];
        let is_decl = matches!(tok.kind, UiTokKind::Keyword(Keyword::Const | Keyword::Var))
            || tok.is_word(body_prefix, "let");
        let prev_is_dot = i
            .checked_sub(1)
            .is_some_and(|p| tokens[p].is_punct(Punctuator::Dot));
        if is_decl && !prev_is_dot && i + 1 < tokens.len() {
            let next = tokens[i + 1];
            if next.kind == UiTokKind::Ident {
                out.push(next.text(body_prefix).to_owned());
                i += 2;
                continue;
            }
            if next.is_punct(Punctuator::LeftBracket) {
                if let Ok(close) = find_matching_delim(body_prefix, next.start, b'[', b']')
                    && let Ok(items) = split_top_level_args(&body_prefix[next.start + 1..close])
                {
                    for it in items {
                        let id = it.split('=').next().unwrap_or(&it).trim();
                        let id = id.strip_prefix("...").unwrap_or(id).trim();
                        if is_valid_ident(id) {
                            out.push(id.to_owned());
                        }
                    }
                }
            } else if next.is_punct(Punctuator::LeftBrace)
                && let Ok(close) = find_matching_delim(body_prefix, next.start, b'{', b'}')
            {
                out.extend(extract_destructured_bindings(
                    &body_prefix[next.start..=close],
                ));
            }
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// JSX raw text normalization (regex/UTF-8 safe, single-pass entity decoding)
// ---------------------------------------------------------------------------

/// Pre-normalizes raw JSX character data (`<Text>make sure it's at http://...</Text>`)
/// into JSX string expressions (`<Text>{"make sure it's at http://..."}</Text>`) before
/// token-based lowering runs on the module source.
pub(super) fn normalize_raw_jsx_text(src: &str) -> Result<String, String> {
    // Strip optional leading UTF-8 BOM so all downstream scanners/parsers see clean text.
    let clean_src = src.strip_prefix('\u{FEFF}').unwrap_or(src);
    if !clean_src.contains('<') {
        return Ok(clean_src.to_owned());
    }
    let (out, _) = normalize_ts_segment(clean_src, 0, None)?;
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
                return Err(err_at(src, start, "unterminated template literal"));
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

        // JavaScript RegExp literal `/pattern/flags` in expression-start position!
        if b == b'/' && can_start_jsx && !(p + 1 < len && bytes[p + 1] == b'>') {
            let mut lex = new_lexer(&src[p..]);
            if let Ok(tok) = lex.next_token_with_goal(LexicalGoal::RegExp)
                && matches!(tok.kind, TokenKind::RegExp(_))
            {
                let next = p + tok.span.end.byte_offset;
                out.push_str(&src[p..next]);
                p = next;
                can_start_jsx = false;
                prev_was_dot = false;
                continue;
            }
        }

        let ch0 = src[p..].chars().next().unwrap();
        if is_ident_start_char(ch0) {
            let mut end = p + ch0.len_utf8();
            while end < len {
                let c = src[end..].chars().next().unwrap();
                if is_ident_continue_char(c) {
                    end += c.len_utf8();
                } else {
                    break;
                }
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
            && let Some((jsx_norm, next_pos)) = try_normalize_jsx_element(src, p, 0)?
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

        out.push(ch0);
        p += ch0.len_utf8();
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
        return Err(err_at(src, start, "unclosed '{'"));
    }
    Ok((out, p))
}

const MAX_JSX_NORM_DEPTH: usize = 128;

fn try_normalize_jsx_element(
    src: &str,
    start: usize,
    depth: usize,
) -> Result<Option<(String, usize)>, String> {
    if depth > MAX_JSX_NORM_DEPTH {
        return Err(err_at(src, start, "JSX nesting depth limit exceeded"));
    }
    let bytes = src.as_bytes();
    let len = bytes.len();
    if start + 1 >= len || bytes[start] != b'<' {
        return Ok(None);
    }
    // JSX Fragment `<>...</>`
    if bytes[start + 1] == b'>' {
        let Some((children_out, after_close)) =
            try_normalize_jsx_children(src, start + 2, "", depth + 1)?
        else {
            return Ok(None);
        };
        return Ok(Some((format!("<>{children_out}"), after_close)));
    }
    let first_tag_ch = src[start + 1..].chars().next().unwrap();
    if !is_ident_start_char(first_tag_ch) {
        return Ok(None);
    }

    let mut tag_end = start + 1 + first_tag_ch.len_utf8();
    while tag_end < len {
        let c = src[tag_end..].chars().next().unwrap();
        if is_ident_continue_char(c) || c == '-' || c == '.' {
            tag_end += c.len_utf8();
        } else {
            break;
        }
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
            let Some((children_out, after_close)) =
                try_normalize_jsx_children(src, p + 1, tag, depth + 1)?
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
        let attr_ch = src[p..].chars().next().unwrap();
        if !is_ident_start_char(attr_ch) {
            return Ok(None);
        }
        let attr_start = p;
        p += attr_ch.len_utf8();
        while p < len {
            let c = src[p..].chars().next().unwrap();
            if is_ident_continue_char(c) || c == '-' || c == ':' {
                p += c.len_utf8();
            } else {
                break;
            }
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
    depth: usize,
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
            let Some((child_jsx, next_pos)) = try_normalize_jsx_element(src, pos, depth)? else {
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
            let ch = src[pos..].chars().next().unwrap();
            pos += ch.len_utf8();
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

/// Single-pass JSX HTML entity decoder (never double-unescapes `&amp;lt;`,
/// supports named entities plus decimal `&#NNN;` and hex `&#xHHH;` entities).
pub(super) fn decode_jsx_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'&'
            && let Some(rel_semi) = s[i + 1..].find(';')
            && rel_semi > 0
            && rel_semi <= 12
        {
            let entity = &s[i + 1..i + 1 + rel_semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{00a0}'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                i += 1 + rel_semi + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
