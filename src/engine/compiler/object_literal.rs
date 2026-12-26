//! Object literal parsing emitting Register HIR directly.

use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    DefineMethodKind, HirConstant, HirOp, IdentAccess, MethodDefComputedOp, MethodDefOp, UnaryOp,
    VReg,
};
use crate::engine::compiler::lexer::{
    NumberKind, Punctuator, TokenKind, quickjs_simple_lookahead_has_line_terminator,
};
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::{IdentifierContext, source_offset};
use crate::engine::compiler::parser::literals::parse_number;
use crate::engine::value::{JsString, PrimitiveValue as Value};

enum ObjectMethodPropertyKey {
    Fixed(JsString),
    Computed(VReg),
}

impl<'source> Parser<'source> {
    pub(super) fn parse_object_literal(&mut self) -> Result<(), Error> {
        if !self.is_punctuator(Punctuator::LeftBrace) {
            return Err(self.syntax_here("expecting '{'"));
        }
        self.advance()?;
        let (_, obj) = self.emit_val_op_at(HirOp::NewObject(0), None);
        self.add_compat_depth(1);
        let mut has_proto = false;

        while !self.is_punctuator(Punctuator::RightBrace) {
            if self.is_punctuator(Punctuator::Ellipsis) {
                let spread_span = self.current().span;
                self.advance_expression_start()?;
                self.parse_assignment_allow_in()?;
                let src = self.pop_val()?;
                self.emit_void_at(
                    HirOp::CopyData { dst: obj, src },
                    Some(source_offset(spread_span)?),
                );
                self.anonymous_function_definition = None;
            } else if self.is_punctuator(Punctuator::Multiply) {
                let function_span = self.current().span;
                self.advance()?;
                let property_key = self.parse_object_method_property_name()?;
                self.parse_generator_method_definition(function_span)?;
                let func = self.pop_val()?;
                self.emit_object_define_method(
                    obj,
                    property_key,
                    func,
                    DefineMethodKind::Method,
                    true,
                )?;
                self.anonymous_function_definition = None;
            } else if self.is_punctuator(Punctuator::LeftBracket) {
                let property_span = self.current().span;
                self.advance_expression_start()?;
                self.parse_assignment_allow_in()?;
                let raw_key = self.pop_val()?;
                let (_, key) = self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::ToPropKey,
                        src: raw_key,
                    },
                    None,
                );
                self.expect_punctuator(Punctuator::RightBracket)?;
                if self.is_punctuator(Punctuator::LeftParen) {
                    self.parse_object_method_definition(property_span, DefineMethodKind::Method)?;
                    let func = self.pop_val()?;
                    self.emit_object_define_method(
                        obj,
                        ObjectMethodPropertyKey::Computed(key),
                        func,
                        DefineMethodKind::Method,
                        true,
                    )?;
                    self.anonymous_function_definition = None;
                } else {
                    if !self.is_punctuator(Punctuator::Colon) {
                        return Err(self.syntax_here("expecting ':'"));
                    }
                    self.advance_expression_start()?;
                    self.add_compat_depth(1);
                    self.parse_assignment_allow_in()?;
                    let val = self.pop_val()?;
                    self.sub_compat_depth(1);
                    if let Some(definition) = self.take_anonymous_function_definition() {
                        self.emit_anonymous_set_name_computed(definition, val, key)?;
                    }
                    self.emit_void_at(HirOp::DefineElem { obj, key, val }, None);
                }
            } else {
                let token = *self.current();
                let mut shorthand = None;
                let mut method_prefix = None;
                let key = match token.kind {
                    TokenKind::Identifier(identifier) => {
                        let name = self.intern_identifier(&identifier);
                        if !identifier.escaped_reserved_word {
                            shorthand = Some(identifier);
                        }
                        if !identifier.has_escape
                            && matches!(identifier.raw, "get" | "set" | "async")
                        {
                            method_prefix = Some(identifier.raw);
                        }
                        self.advance()?;
                        self.names.js_string(name)?
                    }
                    TokenKind::Keyword(keyword) => {
                        self.advance()?;
                        JsString::from_static(keyword.as_str())
                    }
                    TokenKind::String(string) => {
                        if self.current_ir().strict && string.has_legacy_octal_escape {
                            return Err(Error::syntax(
                                "legacy octal escapes are forbidden in strict mode",
                                token.span,
                            ));
                        }
                        self.advance()?;
                        self.decode_string_literal(token.span)?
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
                        parse_number(&number)
                            .map_err(|message| Error::syntax(message, token.span))?
                            .to_js_string()?
                    }
                    TokenKind::PrivateIdentifier(_) => {
                        return Err(self.syntax_here("invalid property name"));
                    }
                    _ => return Err(self.syntax_here("invalid property name")),
                };

                let next_starts_property_name = matches!(
                    self.current().kind,
                    TokenKind::Identifier(_)
                        | TokenKind::Keyword(_)
                        | TokenKind::String(_)
                        | TokenKind::Number(_)
                        | TokenKind::PrivateIdentifier(_)
                        | TokenKind::Punctuator(Punctuator::LeftBracket)
                );
                let async_prefix_has_line_terminator = method_prefix == Some("async")
                    && quickjs_simple_lookahead_has_line_terminator(
                        &self.lexer.source()[token.span.end.byte_offset..],
                    );
                let is_method_prefix = method_prefix.is_some_and(|prefix| {
                    (next_starts_property_name
                        || (prefix == "async" && self.is_punctuator(Punctuator::Multiply)))
                        && (prefix != "async" || !async_prefix_has_line_terminator)
                });
                if self.is_punctuator(Punctuator::LeftParen) {
                    self.parse_object_method_definition(token.span, DefineMethodKind::Method)?;
                    let func = self.pop_val()?;
                    self.emit_object_define_method(
                        obj,
                        ObjectMethodPropertyKey::Fixed(key),
                        func,
                        DefineMethodKind::Method,
                        true,
                    )?;
                    self.anonymous_function_definition = None;
                } else if is_method_prefix {
                    let method_prefix = method_prefix
                        .ok_or_else(|| Error::internal("object method prefix disappeared"))?;
                    let async_generator = method_prefix == "async"
                        && self.consume_punctuator(Punctuator::Multiply)?;
                    let property_key = self.parse_object_method_property_name()?;
                    let method_kind = match (method_prefix, async_generator) {
                        ("async", true) => {
                            self.parse_async_generator_method_definition(token.span)?;
                            DefineMethodKind::Method
                        }
                        ("async", false) => {
                            self.parse_async_method_definition(token.span)?;
                            DefineMethodKind::Method
                        }
                        ("get", false) => {
                            self.parse_object_method_definition(
                                token.span,
                                DefineMethodKind::Getter,
                            )?;
                            DefineMethodKind::Getter
                        }
                        ("set", false) => {
                            self.parse_object_method_definition(
                                token.span,
                                DefineMethodKind::Setter,
                            )?;
                            DefineMethodKind::Setter
                        }
                        _ => {
                            return Err(Error::internal("invalid object method prefix"));
                        }
                    };
                    let func = self.pop_val()?;
                    self.emit_object_define_method(obj, property_key, func, method_kind, true)?;
                    self.anonymous_function_definition = None;
                } else if self.is_punctuator(Punctuator::Colon) {
                    self.advance_expression_start()?;
                    self.parse_assignment_allow_in()?;
                    let val = self.pop_val()?;
                    if key == JsString::from_static("__proto__") {
                        if has_proto {
                            return Err(Error::syntax(
                                "duplicate __proto__ property name",
                                token.span,
                            ));
                        }
                        has_proto = true;
                        self.anonymous_function_definition = None;
                        self.emit_void_at(HirOp::SetProto { obj, proto: val }, None);
                    } else {
                        let key_constant =
                            self.add_constant(HirConstant::Primitive(Value::String(key)))?;
                        if let Some(definition) = self.take_anonymous_function_definition() {
                            self.emit_anonymous_set_name_fixed(definition, val, key_constant)?;
                        }
                        self.emit_void_at(
                            HirOp::DefineField {
                                obj,
                                name: key_constant,
                                val,
                            },
                            None,
                        );
                    }
                } else if let Some(identifier) = shorthand {
                    self.validate_identifier(
                        &identifier,
                        token.span,
                        self.current_ir().strict,
                        IdentifierContext::Reference,
                    )?;
                    let name = self.intern_identifier(&identifier);
                    let scope = self.current_ir().context.current_scope;
                    let (_, val) = self.emit_unresolved_ident(
                        name,
                        token.span,
                        scope,
                        IdentAccess::Get,
                        VReg::NONE,
                        VReg::NONE,
                        None,
                    )?;
                    let key_constant =
                        self.add_constant(HirConstant::Primitive(Value::String(key)))?;
                    self.emit_void_at(
                        HirOp::DefineField {
                            obj,
                            name: key_constant,
                            val,
                        },
                        None,
                    );
                    self.anonymous_function_definition = None;
                } else {
                    return Err(self.syntax_here("expecting ':'"));
                }
            }

            if !self.is_punctuator(Punctuator::Comma) {
                break;
            }
            self.advance()?;
        }
        self.expect_punctuator(Punctuator::RightBrace)?;
        self.sub_compat_depth(1);
        self.push_val(obj);
        self.anonymous_function_definition = None;
        Ok(())
    }

    pub(in crate::engine::compiler) fn emit_define_method_fixed(
        &mut self,
        obj: VReg,
        key: u32,
        func: VReg,
        kind: DefineMethodKind,
        enumerable: bool,
    ) -> Result<(), Error> {
        if self.is_summary() {
            if kind == DefineMethodKind::Method {
                let maybe_inferred = {
                    let ctx = &self.current_ir().context;
                    match (ctx.summary_last_make_closure, &ctx.summary_last_string) {
                        (Some((mc_vreg, child_id)), Some((cid, s)))
                            if mc_vreg == func && *cid == key =>
                        {
                            Some((child_id, s.clone()))
                        }
                        _ => None,
                    }
                };
                if let Some((child_id, name)) = maybe_inferred {
                    let is_anon = self.functions[child_id]
                        .function_name
                        .is_none_or(|nid| self.names.name(nid).is_empty());
                    if is_anon {
                        self.record_child_inferred_name(child_id, Some(name));
                    }
                }
            }
            self.emit_void_at(HirOp::DefineMethod(0), None);
            return Ok(());
        }
        let idx = u32::try_from(self.current_ir().hir.cold.method_defs.len()).map_err(|_| {
            Error::new(
                crate::engine::api::error::ErrorKind::JsInternal,
                "too many compiler operands",
            )
        })?;
        self.current_ir_mut()
            .hir
            .cold
            .method_defs
            .push(MethodDefOp {
                obj,
                key,
                func,
                kind,
                enumerable,
            });
        self.emit_void_at(HirOp::DefineMethod(idx), None);
        Ok(())
    }

    pub(in crate::engine::compiler) fn emit_define_method_computed(
        &mut self,
        obj: VReg,
        key: VReg,
        func: VReg,
        kind: DefineMethodKind,
        enumerable: bool,
    ) -> Result<(), Error> {
        if self.is_summary() {
            self.emit_void_at(HirOp::DefineMethodComputed(0), None);
            return Ok(());
        }
        let idx =
            u32::try_from(self.current_ir().hir.cold.method_defs_computed.len()).map_err(|_| {
                Error::new(
                    crate::engine::api::error::ErrorKind::JsInternal,
                    "too many compiler operands",
                )
            })?;
        self.current_ir_mut()
            .hir
            .cold
            .method_defs_computed
            .push(MethodDefComputedOp {
                obj,
                key,
                func,
                kind,
                enumerable,
            });
        self.emit_void_at(HirOp::DefineMethodComputed(idx), None);
        Ok(())
    }

    fn emit_object_define_method(
        &mut self,
        obj: VReg,
        property_key: ObjectMethodPropertyKey,
        func: VReg,
        kind: DefineMethodKind,
        enumerable: bool,
    ) -> Result<(), Error> {
        match property_key {
            ObjectMethodPropertyKey::Fixed(key) => {
                let key_constant = self.add_constant(HirConstant::Primitive(Value::String(key)))?;
                self.emit_define_method_fixed(obj, key_constant, func, kind, enumerable)
            }
            ObjectMethodPropertyKey::Computed(key) => {
                self.emit_define_method_computed(obj, key, func, kind, enumerable)
            }
        }
    }

    fn parse_object_method_property_name(&mut self) -> Result<ObjectMethodPropertyKey, Error> {
        let token = *self.current();
        let key = match token.kind {
            TokenKind::Identifier(identifier) => {
                self.advance()?;
                self.intern_identifier_string(&identifier)?
            }
            TokenKind::Keyword(keyword) => {
                self.advance()?;
                JsString::from_static(keyword.as_str())
            }
            TokenKind::String(string) => {
                if self.current_ir().strict && string.has_legacy_octal_escape {
                    return Err(Error::syntax(
                        "legacy octal escapes are forbidden in strict mode",
                        token.span,
                    ));
                }
                self.advance()?;
                self.decode_string_literal(token.span)?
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
                parse_number(&number)
                    .map_err(|message| Error::syntax(message, token.span))?
                    .to_js_string()?
            }
            TokenKind::Punctuator(Punctuator::LeftBracket) => {
                self.advance_expression_start()?;
                self.parse_assignment_allow_in()?;
                let raw = self.pop_val()?;
                let (_, key) = self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::ToPropKey,
                        src: raw,
                    },
                    None,
                );
                self.expect_punctuator(Punctuator::RightBracket)?;
                return Ok(ObjectMethodPropertyKey::Computed(key));
            }
            TokenKind::PrivateIdentifier(_) => {
                return Err(self.syntax_here("invalid property name"));
            }
            _ => return Err(self.syntax_here("invalid property name")),
        };
        Ok(ObjectMethodPropertyKey::Fixed(key))
    }
}
