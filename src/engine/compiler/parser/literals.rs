//! Primary expressions and array literals emitting Register HIR directly.

use crate::engine::api::error::{Error, ErrorKind, NativeErrorMessage};
use crate::engine::compiler::hir::outline::{
    CachedRegExp, MAX_CACHED_REGEXP_PATTERN_BYTES, MAX_CACHED_REGEXPS,
};
use crate::engine::compiler::hir::{
    ExecutionKind, FunctionKind, HirConstant, HirOp, IdentAccess, UnaryOp, VReg,
};
use crate::engine::compiler::lexer::{
    Keyword, LexicalGoal, NumberKind, NumericRadix, Punctuator, RegExpLiteral, Span, Token,
    TokenKind,
};
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::{
    IdentifierContext, source_offset, strict_reserved_identifier,
};
use crate::engine::compiler::pseudo_binding::THIS_LOCAL_NAME;
use crate::engine::compiler::stack_guard::ParserStackFrame;
use crate::engine::value::bigint::JsBigInt;
use crate::engine::value::{JsString, PrimitiveValue as Value};
use num_bigint::BigUint;
use num_traits::ToPrimitive;
use std::borrow::Cow;

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn parse_primary(
        &mut self,
        import_call_allowed: bool,
    ) -> Result<(), Error> {
        if matches!(
            self.current().kind,
            TokenKind::Punctuator(Punctuator::Divide | Punctuator::DivideAssign)
        ) {
            self.relex_current_with_goal(LexicalGoal::RegExp)?;
        }
        let token = *self.current();
        self.anonymous_function_definition = None;
        match token.kind {
            TokenKind::Keyword(Keyword::Null) => {
                self.advance()?;
                self.emit_null();
            }
            TokenKind::Keyword(Keyword::False) => {
                self.advance()?;
                self.emit_bool(false);
            }
            TokenKind::Keyword(Keyword::True) => {
                self.advance()?;
                self.emit_bool(true);
            }
            TokenKind::Keyword(Keyword::This) => {
                self.advance()?;
                if self.current_ir().derived_class_constructor
                    || matches!(self.current_ir().kind, FunctionKind::Arrow)
                {
                    let name = self.pseudo_name(THIS_LOCAL_NAME);
                    let scope = self.current_ir().context.current_scope;
                    let (_, dst) = self.emit_unresolved_ident(
                        name,
                        token.span,
                        scope,
                        IdentAccess::Get,
                        VReg::NONE,
                        VReg::NONE,
                        None,
                    )?;
                    self.push_val(dst);
                } else {
                    self.emit_push_at(HirOp::This, None);
                }
            }
            TokenKind::Number(number) => {
                if self.current_ir().strict
                    && matches!(
                        number.kind,
                        NumberKind::LegacyOctal | NumberKind::LegacyDecimal
                    )
                {
                    return Err(Error::syntax(
                        "legacy leading-zero numeric literals are forbidden in strict mode",
                        token.span,
                    ));
                }
                self.advance()?;
                if self.is_summary() && !matches!(number.kind, NumberKind::BigInt(_)) {
                    // Lexer already validated non-BigInt numeric syntax; only
                    // avoid BigInt here so oversized BigInt errors still fire in Pass 1.
                    if matches!(number.kind, NumberKind::Integer(NumericRadix::Decimal))
                        && number.raw.len() <= 9
                    {
                        self.emit_push_at(HirOp::ConstInt(0), None);
                    } else {
                        let index = self.reserve_summary_constant()?;
                        self.emit_push_at(HirOp::Const(index), None);
                    }
                } else {
                    let value = parse_number(&number)
                        .map_err(|message| Error::syntax(message, token.span))?;
                    self.emit_value(value)?;
                }
            }
            TokenKind::String(string) => {
                if self.current_ir().strict && string.has_legacy_octal_escape {
                    return Err(Error::syntax(
                        "legacy octal escapes are forbidden in strict mode",
                        token.span,
                    ));
                }
                self.advance()?;
                if self.is_summary() {
                    // Lexer already validated escapes and UTF-16 string length.
                    let index = self.reserve_summary_constant()?;
                    self.emit_push_at(HirOp::Const(index), None);
                } else {
                    self.emit_atom_string(self.decode_string_literal(token.span)?)?;
                }
            }
            TokenKind::Punctuator(Punctuator::LeftParen) => {
                self.advance()?;
                self.parse_recursion(ParserStackFrame::Parenthesized, Self::parse_expression)?;
                self.expect_punctuator(Punctuator::RightParen)?;
            }
            TokenKind::Punctuator(Punctuator::LeftBrace) => {
                self.parse_recursion(ParserStackFrame::ObjectLiteral, Self::parse_object_literal)?;
            }
            TokenKind::Punctuator(Punctuator::LeftBracket) => {
                self.parse_recursion(ParserStackFrame::ArrayLiteral, Self::parse_array_literal)?;
            }
            TokenKind::Template(_) => {
                self.parse_template_literal()?;
            }
            TokenKind::Identifier(ref identifier)
                if self.is_unescaped_name(identifier, "async") && self.async_function_ahead() =>
            {
                self.parse_function_expression()?;
            }
            TokenKind::Identifier(identifier) => {
                let name = self.intern_identifier(&identifier);
                self.reject_forbidden_identifier_reference(self.names.name(name), token.span)?;
                self.validate_identifier(
                    &identifier,
                    token.span,
                    self.current_ir().strict,
                    IdentifierContext::Reference,
                )?;
                self.advance()?;
                self.emit_ident_get(name, token.span, None)?;
            }
            TokenKind::Keyword(Keyword::Function) => {
                self.parse_function_expression()?;
            }
            TokenKind::Keyword(Keyword::Class) => {
                self.parse_class_expression()?;
            }
            TokenKind::Keyword(Keyword::New) => {
                self.parse_new_expression()?;
            }
            TokenKind::Keyword(Keyword::Super) => {
                self.parse_super_property(token.span)?;
            }
            TokenKind::Keyword(
                keyword @ (Keyword::Const
                | Keyword::Enum
                | Keyword::Export
                | Keyword::Extends
                | Keyword::Var),
            ) => {
                return Err(self.syntax_here(format!(
                    "unexpected token in expression: '{}'",
                    keyword.as_str()
                )));
            }
            TokenKind::Keyword(Keyword::Import) => {
                self.parse_import_expression(token.span, import_call_allowed)?;
            }
            TokenKind::Keyword(Keyword::Yield)
                if matches!(
                    self.current_ir().execution_kind,
                    ExecutionKind::Generator | ExecutionKind::AsyncGenerator
                ) =>
            {
                return Err(self.syntax_here("unexpected token in expression: 'yield'"));
            }
            TokenKind::Keyword(keyword)
                if self.current_ir().strict && strict_reserved_identifier(keyword) =>
            {
                return Err(self.syntax_here(format!(
                    "unexpected token in expression: '{}'",
                    keyword.as_str()
                )));
            }
            TokenKind::Keyword(keyword) => {
                return Err(self.syntax_here(format!(
                    "unexpected token in expression: '{}'",
                    keyword.as_str()
                )));
            }
            TokenKind::RegExp(literal) => {
                self.parse_regexp_literal(token, literal)?;
                self.advance()?;
            }
            TokenKind::PrivateIdentifier(identifier) => {
                let mut message = NativeErrorMessage::new();
                message.push_utf8("unexpected token in expression: '");
                message.push_utf8(identifier.raw);
                message.push_utf8("'");
                return Err(
                    Error::from_native_message(ErrorKind::Syntax, message).with_span(token.span)
                );
            }
            TokenKind::Punctuator(punctuator) => {
                return Err(self.syntax_here(format!(
                    "unexpected token in expression: '{}'",
                    punctuator.as_str()
                )));
            }
            TokenKind::RawAscii(0) | TokenKind::Eof => {
                return Err(self.syntax_here("unexpected token in expression: ''"));
            }
            TokenKind::RawAscii(byte) => {
                return Err(self.syntax_here(format!(
                    "unexpected token in expression: '{}'",
                    char::from(byte)
                )));
            }
        }
        Ok(())
    }

    fn parse_regexp_literal(
        &mut self,
        token: Token<'source>,
        literal: RegExpLiteral<'source>,
    ) -> Result<(), Error> {
        let span_start = u32::try_from(token.span.start.byte_offset)
            .map_err(|_| Error::internal("regexp source range overflowed"))?;
        let span_end = u32::try_from(token.span.end.byte_offset)
            .map_err(|_| Error::internal("regexp source range overflowed"))?;
        let pattern_len = u32::try_from(literal.pattern.len())
            .map_err(|_| Error::internal("regexp source range overflowed"))?;
        let lex_context = self.lexer.context();

        if self.is_single_function()
            && let Some(cached) =
                self.take_pass2_cached_regexp(span_start, span_end, pattern_len, lex_context)
        {
            let constant = self.add_constant(HirConstant::RegExp {
                pattern: cached.pattern,
                flags: cached.flags,
            })?;
            self.emit_push_at(HirOp::NewRegExp(constant), Some(source_offset(token.span)?));
            return Ok(());
        }

        let pattern_start = token
            .span
            .start
            .byte_offset
            .checked_add(1)
            .ok_or_else(|| Error::internal("regexp source range overflowed"))?;
        let pattern_end = pattern_start
            .checked_add(literal.pattern.len())
            .ok_or_else(|| Error::internal("regexp source range overflowed"))?;
        let pattern = self
            .lexer
            .source_range_to_js_string(pattern_start..pattern_end)?
            .ok_or_else(|| Error::internal("regexp source range is invalid"))?;
        // Compile to validate syntax/flags/capture/register limits identically
        // in Pass 1 (or on Pass-2 cache miss), then extract only the validated
        // 2-byte `RegExpFlags` and immediately drop the compiled program.
        let flags = compile_regexp_units(&pattern, literal.flags, token.span)?.flags();

        if self.is_summary() {
            let cache_state = self.lookahead.get_mut();
            let within_budget = cache_state.regexp_cache_entries < MAX_CACHED_REGEXPS
                && cache_state
                    .regexp_cache_pattern_bytes
                    .saturating_add(literal.pattern.len())
                    <= MAX_CACHED_REGEXP_PATTERN_BYTES;
            if within_budget {
                cache_state.regexp_cache_entries += 1;
                cache_state.regexp_cache_pattern_bytes += literal.pattern.len();
                if let Some(outline) = self.current_ir().hir.outline.as_deref() {
                    outline.push_cached_regexp(CachedRegExp {
                        span_start,
                        span_end,
                        pattern_len,
                        lex_context,
                        pattern,
                        flags,
                    });
                }
            }
            let constant = self.reserve_summary_constant()?;
            self.emit_push_at(HirOp::NewRegExp(constant), None);
            return Ok(());
        }

        let constant = self.add_constant(HirConstant::RegExp { pattern, flags })?;
        self.emit_push_at(HirOp::NewRegExp(constant), Some(source_offset(token.span)?));
        Ok(())
    }

    fn take_pass2_cached_regexp(
        &mut self,
        span_start: u32,
        span_end: u32,
        pattern_len: u32,
        lex_context: crate::engine::compiler::lexer::LexContext,
    ) -> Option<CachedRegExp> {
        let cached = &mut self.single_skip.as_mut()?.cached_regexps;
        // `cached` is sorted descending by `span_start` (reversed from Pass-1
        // ascending parse order). Discard any stale entries before `span_start`
        // so both stack-top hits and repeated misses past the cache cap stay
        // O(1) amortized with zero linear scans.
        while cached.last().is_some_and(|top| top.span_start < span_start) {
            cached.pop();
        }
        if let Some(top) = cached.last()
            && top.span_start == span_start
            && top.span_end == span_end
            && top.pattern_len == pattern_len
            && top.lex_context == lex_context
        {
            return cached.pop();
        }
        // Only inspect equal-`span_start` entries (at most one per lexical
        // context at the exact same source offset).
        let mut idx = cached.len();
        while idx > 0 {
            idx -= 1;
            let entry = &cached[idx];
            if entry.span_start != span_start {
                break;
            }
            if entry.span_end == span_end
                && entry.pattern_len == pattern_len
                && entry.lex_context == lex_context
            {
                return Some(cached.remove(idx));
            }
        }
        None
    }

    pub(in crate::engine::compiler) fn reject_forbidden_identifier_reference(
        &self,
        name: &str,
        span: Span,
    ) -> Result<(), Error> {
        if name == "arguments" && self.current_ir().arguments_forbidden {
            return Err(Error::syntax(
                "'arguments' identifier is not allowed in class field initializer",
                span,
            ));
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_array_literal(&mut self) -> Result<(), Error> {
        const DENSE_PREFIX_LIMIT: u32 = 32;
        const MAX_STATIC_INDEX: u32 = i32::MAX as u32;

        if !self.is_punctuator(Punctuator::LeftBracket) {
            return Err(self.syntax_here("expecting '['"));
        }
        self.advance_expression_start()?;
        let mut prefix_vals = [VReg::NONE; DENSE_PREFIX_LIMIT as usize];
        let mut prefix_len = 0usize;
        let mut index = 0_u32;

        while !self.is_punctuator(Punctuator::RightBracket) && index < DENSE_PREFIX_LIMIT {
            if self.is_punctuator(Punctuator::Comma) || self.is_punctuator(Punctuator::Ellipsis) {
                break;
            }
            self.parse_assignment_allow_in()?;
            let v = self.pop_val()?;
            self.add_compat_depth(1);
            prefix_vals[prefix_len] = v;
            prefix_len += 1;
            index += 1;
            if self.is_punctuator(Punctuator::Comma) {
                self.advance_expression_start()?;
            } else if !self.is_punctuator(Punctuator::RightBracket) {
                self.expect_punctuator(Punctuator::RightBracket)?;
            }
        }
        self.sub_compat_depth(prefix_len);
        self.add_compat_depth(1);
        let range = self
            .current_ir_mut()
            .hir
            .push_args(&prefix_vals[..prefix_len]);
        let (_, arr) = self.emit_val_op_at(HirOp::NewArray(range), None);

        let mut need_length = false;
        while !self.is_punctuator(Punctuator::RightBracket) && index < MAX_STATIC_INDEX {
            if self.is_punctuator(Punctuator::Ellipsis) {
                break;
            }
            need_length = true;
            if !self.is_punctuator(Punctuator::Comma) {
                self.parse_assignment_allow_in()?;
                let val = self.pop_val()?;
                let key = if self.is_summary() {
                    self.reserve_summary_constant()?
                } else {
                    self.add_constant(HirConstant::Primitive(Value::String(
                        JsString::try_from_utf8(&index.to_string())?,
                    )))?
                };
                self.emit_void_at(
                    HirOp::DefineField {
                        obj: arr,
                        name: key,
                        val,
                    },
                    None,
                );
                need_length = false;
            }
            index += 1;
            if self.is_punctuator(Punctuator::Comma) {
                self.advance_expression_start()?;
            } else if !self.is_punctuator(Punctuator::RightBracket) {
                self.expect_punctuator(Punctuator::RightBracket)?;
            }
        }

        if self.is_punctuator(Punctuator::RightBracket) {
            if need_length {
                let length = if self.is_summary() {
                    self.reserve_summary_constant()?
                } else {
                    self.add_constant(HirConstant::Primitive(Value::String(
                        JsString::from_static("length"),
                    )))?
                };
                let (_, len_val) = self.emit_val_op_at(
                    HirOp::ConstInt(
                        i32::try_from(index)
                            .map_err(|_| Error::internal("Array literal index does not fit i32"))?,
                    ),
                    None,
                );
                self.emit_void_at(
                    HirOp::PutField {
                        obj: arr,
                        name: length,
                        val: len_val,
                    },
                    None,
                );
            }
            self.expect_punctuator(Punctuator::RightBracket)?;
            self.sub_compat_depth(1);
            self.push_val(arr);
            self.anonymous_function_definition = None;
            return Ok(());
        }

        self.add_compat_depth(1);
        let (_, mut cur_idx) = self.emit_val_op_at(
            HirOp::ConstInt(
                i32::try_from(index)
                    .map_err(|_| Error::internal("Array literal index does not fit i32"))?,
            ),
            None,
        );
        while !self.is_punctuator(Punctuator::RightBracket) {
            if self.is_punctuator(Punctuator::Ellipsis) {
                self.advance_expression_start()?;
                self.parse_assignment_allow_in()?;
                let src = self.pop_val()?;
                let (_, next_idx) = self.emit_val_op_at(
                    HirOp::AppendSpread {
                        arr,
                        idx: cur_idx,
                        src,
                    },
                    None,
                );
                cur_idx = next_idx;
            } else {
                need_length = true;
                if !self.is_punctuator(Punctuator::Comma) {
                    self.parse_assignment_allow_in()?;
                    let val = self.pop_val()?;
                    self.emit_void_at(
                        HirOp::DefineElem {
                            obj: arr,
                            key: cur_idx,
                            val,
                        },
                        None,
                    );
                    need_length = false;
                }
                let (_, next_idx) = self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::Inc,
                        src: cur_idx,
                    },
                    None,
                );
                cur_idx = next_idx;
            }
            if !self.is_punctuator(Punctuator::Comma) {
                break;
            }
            self.advance_expression_start()?;
        }

        if need_length {
            let length = if self.is_summary() {
                self.reserve_summary_constant()?
            } else {
                self.add_constant(HirConstant::Primitive(Value::String(
                    JsString::from_static("length"),
                )))?
            };
            self.emit_void_at(
                HirOp::PutField {
                    obj: arr,
                    name: length,
                    val: cur_idx,
                },
                None,
            );
        }
        self.expect_punctuator(Punctuator::RightBracket)?;
        self.sub_compat_depth(2);
        self.push_val(arr);
        self.anonymous_function_definition = None;
        Ok(())
    }
}

fn compile_regexp_units(
    pattern: &JsString,
    flags_raw: &str,
    span: Span,
) -> Result<oxide_regexp::CompiledRegExp, Error> {
    #[cfg(test)]
    regexp_compile_probe::record_compile();

    let mut pattern_stack = [0u16; 128];
    let pattern_owned;
    let pattern_units: &[u16] = if pattern.len() <= pattern_stack.len() {
        let mut len = 0;
        for unit in pattern.utf16_units() {
            pattern_stack[len] = unit;
            len += 1;
        }
        &pattern_stack[..len]
    } else {
        pattern_owned = pattern.utf16_units().collect::<Vec<_>>();
        &pattern_owned
    };

    let mut flags_stack = [0u16; 16];
    let flags_owned;
    let flags_units: &[u16] = if flags_raw.len() <= flags_stack.len() {
        let mut len = 0;
        for unit in flags_raw.encode_utf16() {
            flags_stack[len] = unit;
            len += 1;
        }
        &flags_stack[..len]
    } else {
        let flags = JsString::try_from_utf8(flags_raw)?;
        flags_owned = flags.utf16_units().collect::<Vec<_>>();
        &flags_owned
    };

    oxide_regexp::compile(pattern_units, flags_units).map_err(|error| {
        let kind = match error.kind() {
            oxide_regexp::CompileErrorKind::Internal => ErrorKind::JsInternal,
            oxide_regexp::CompileErrorKind::Syntax
            | oxide_regexp::CompileErrorKind::TooManyCaptures
            | oxide_regexp::CompileErrorKind::TooManyRegisters => ErrorKind::Syntax,
        };
        let message = oxide_regexp::javascript_compile_error_message(&error).to_owned();
        Error::new(kind, message).with_span(span)
    })
}

pub(in crate::engine::compiler) fn parse_number(
    number: &crate::engine::compiler::lexer::NumberLiteral<'_>,
) -> Result<Value, String> {
    let integer = match number.kind {
        NumberKind::Integer(radix) => Some(radix_digits(number.raw, radix)),
        NumberKind::LegacyOctal => Some((number.raw, 8)),
        _ => None,
    };
    if let Some((digits, radix)) = integer
        && let Some(value) = small_integer(digits, radix)
    {
        return Ok(Value::number(value as f64));
    }
    let raw = if number.raw.contains('_') {
        Cow::Owned(number.raw.replace('_', ""))
    } else {
        Cow::Borrowed(number.raw)
    };
    if let NumberKind::BigInt(radix) = number.kind {
        let literal = raw
            .strip_suffix('n')
            .ok_or_else(|| "BigInt literal is missing its suffix".to_owned())?;
        let (digits, base) = match radix {
            NumericRadix::Binary => (literal.get(2..).unwrap_or_default(), 2),
            NumericRadix::Octal => (literal.get(2..).unwrap_or_default(), 8),
            NumericRadix::Decimal => (literal, 10),
            NumericRadix::Hexadecimal => (literal.get(2..).unwrap_or_default(), 16),
        };
        return JsBigInt::parse_radix(digits, base)
            .map(Value::BigInt)
            .map_err(|error| error.to_string());
    }

    let value = match number.kind {
        NumberKind::Integer(radix) => parse_radix_literal(&raw, radix)?,
        NumberKind::Float | NumberKind::LegacyDecimal => raw
            .parse::<f64>()
            .map_err(|_| format!("invalid numeric literal '{raw}'"))?,
        NumberKind::LegacyOctal => parse_digits(&raw, 8)?,
        NumberKind::BigInt(_) => unreachable!("handled above"),
    };
    Ok(Value::number(value))
}

pub(in crate::engine::compiler) fn parse_radix_literal(
    raw: &str,
    radix: NumericRadix,
) -> Result<f64, String> {
    let (digits, base) = radix_digits(raw, radix);
    parse_digits(digits, base)
}

fn radix_digits(raw: &str, radix: NumericRadix) -> (&str, u32) {
    match radix {
        NumericRadix::Binary => (raw.get(2..).unwrap_or_default(), 2),
        NumericRadix::Octal => (raw.get(2..).unwrap_or_default(), 8),
        NumericRadix::Decimal => (raw, 10),
        NumericRadix::Hexadecimal => (raw.get(2..).unwrap_or_default(), 16),
    }
}

fn small_integer(digits: &str, radix: u32) -> Option<u64> {
    let mut value = 0u64;
    let mut any_digit = false;
    for byte in digits.bytes() {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            b'_' => continue,
            _ => return None,
        };
        if u32::from(digit) >= radix {
            return None;
        }
        any_digit = true;
        value = value
            .checked_mul(u64::from(radix))?
            .checked_add(u64::from(digit))?;
    }
    any_digit.then_some(value)
}

pub(in crate::engine::compiler) fn parse_digits(digits: &str, radix: u32) -> Result<f64, String> {
    if digits.is_empty() {
        return Err("numeric literal has no digits".to_owned());
    }
    let value = BigUint::parse_bytes(digits.as_bytes(), radix)
        .ok_or_else(|| format!("invalid base-{radix} numeric literal"))?;
    Ok(value.to_f64().unwrap_or(f64::INFINITY))
}

#[cfg(test)]
pub(in crate::engine::compiler) mod regexp_compile_probe {
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<usize> = const { Cell::new(0) };
    }

    pub(in crate::engine::compiler) fn count<R>(f: impl FnOnce() -> R) -> (R, usize) {
        let prev = COUNT.replace(0);
        struct Restore(usize);
        impl Drop for Restore {
            fn drop(&mut self) {
                COUNT.set(self.0);
            }
        }
        let guard = Restore(prev);
        let result = f();
        let calls = COUNT.get();
        drop(guard);
        (result, calls)
    }

    #[inline]
    pub(super) fn record_compile() {
        COUNT.set(COUNT.get() + 1);
    }
}
