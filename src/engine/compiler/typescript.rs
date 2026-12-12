//! Single-pass TypeScript type stripping, `const enum` / `enum` lowering, and
//! `interface` / primitive type extraction for Perceus & register lowering.
//!
//! Active exclusively when `parser.typescript` is `true` (selected by `.ts` /
//! `.mts` / `.cts` filenames, `CompileOptions::typescript`, or `--typescript`).
//! Pure ECMAScript compilation never enters these rules.

use oxide_core::FxHashMap;

use crate::engine::api::error::Error;
#[cfg(feature = "typescript")]
use crate::engine::code::bytecode::Instruction;
#[cfg(feature = "typescript")]
use crate::engine::code::function::metadata::TsFieldType;
use crate::engine::code::function::metadata::{TsStructSchema, TsTypeHint};
use crate::engine::compiler::lexer::Lexer;
#[cfg(feature = "typescript")]
use crate::engine::compiler::lexer::{
    Keyword, LexicalGoal, Position, Punctuator, TemplatePartKind, TokenKind,
};
#[cfg(feature = "typescript")]
use crate::engine::compiler::model::ir::{IdentifierAccess, IrConstant, IrOp};
use crate::engine::compiler::names::NameId;
#[cfg(feature = "typescript")]
use crate::engine::compiler::parser::context::ForHeadDelimiter;
use crate::engine::compiler::parser::context::{Parser, StatementPosition};
#[cfg(feature = "typescript")]
use crate::engine::compiler::parser::diagnostics::IdentifierContext;
#[cfg(feature = "typescript")]
use crate::engine::compiler::parser::literals::parse_number;
use crate::engine::value::JsString;
#[cfg(feature = "typescript")]
use crate::engine::value::PrimitiveValue as Value;

/// Compile-time value of a `const enum` member inlined at member-access sites.
#[cfg_attr(not(feature = "typescript"), allow(dead_code))]
#[derive(Clone, Debug)]
pub(in crate::engine::compiler) enum TsConstEnumMember {
    Int(i32),
    Float(f64),
    String(JsString),
}

/// Compact parser-lifetime table of TypeScript types, ordered `interface`/object
/// schemas, and `const enum` constants.
#[derive(Debug, Default)]
pub(in crate::engine::compiler) struct TsTypeEnv {
    /// Ordered `interface` / object-type schemas (`0..u16::MAX`).
    pub(in crate::engine::compiler) schemas: Vec<TsStructSchema>,
    /// Deduplication index from exact field layout to `schemas` index.
    #[cfg(feature = "typescript")]
    schema_index: FxHashMap<TsStructSchema, u16>,
    /// `interface Name { ... }` -> schema index in `schemas`.
    #[cfg(feature = "typescript")]
    pub(in crate::engine::compiler) interfaces: FxHashMap<NameId, u16>,
    /// `type Alias = ...` -> extracted `TsTypeHint`.
    #[cfg(feature = "typescript")]
    pub(in crate::engine::compiler) aliases: FxHashMap<NameId, TsTypeHint>,
    /// `const enum Name { Member = ... }` -> compile-time constant table.
    pub(in crate::engine::compiler) const_enums:
        FxHashMap<NameId, FxHashMap<String, TsConstEnumMember>>,
    /// Interfaces exceeding `MAX_PACKED_FIELDS`: `(name_id, byte_offset, field_count)`.
    pub(in crate::engine::compiler) oversized_interfaces: Vec<(NameId, usize, usize)>,
    #[cfg(feature = "typescript")]
    last_overflow_field_count: usize,
}

#[cfg(feature = "typescript")]
impl TsTypeEnv {
    pub(in crate::engine::compiler) fn register_schema(
        &mut self,
        fields: Vec<(Box<str>, TsFieldType)>,
    ) -> Option<u16> {
        if fields.is_empty()
            || fields.len() > oxide_core::bytecode::MAX_PACKED_FIELDS
            || self.schemas.len() >= u16::MAX as usize
        {
            return None;
        }
        let schema = TsStructSchema {
            fields: fields.into_boxed_slice(),
        };
        if let Some(&id) = self.schema_index.get(&schema) {
            return Some(id);
        }
        let id = self.schemas.len() as u16;
        self.schema_index.insert(schema.clone(), id);
        self.schemas.push(schema);
        Some(id)
    }
}

#[cfg(feature = "typescript")]
impl<'source> Parser<'source> {
    /// True when the current token is an unescaped identifier or strict contextual keyword spelling `word`.
    pub(in crate::engine::compiler) fn is_ts_contextual(&self, word: &str) -> bool {
        match &self.current().kind {
            TokenKind::Identifier(id) => !id.has_escape && id.raw == word,
            TokenKind::Keyword(kw) => kw.as_str() == word,
            _ => false,
        }
    }

    /// Probe the token immediately following `self.current()` without mutating parser state.
    pub(in crate::engine::compiler) fn peek_next_div_token(
        &self,
    ) -> Option<crate::engine::compiler::lexer::Token<'source>> {
        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.end);
        self.probe_token(&mut lexer, LexicalGoal::Div).ok()
    }

    /// Whether the current token begins a TypeScript-only statement or declaration
    /// (`interface`, `type Alias = ...`, `const enum`, `enum`, or `declare ...`).
    pub(in crate::engine::compiler) fn try_parse_ts_statement(
        &mut self,
        position: StatementPosition,
    ) -> Result<bool, Error> {
        if !self.typescript || !position.allows_other_declaration() {
            return Ok(false);
        }

        // 1. `declare ...` ambient declaration (produces zero runtime bytecode).
        if self.is_ts_contextual("declare")
            && let Some(next) = self.peek_next_div_token()
            && !next.line_terminator_before
            && self.can_follow_ts_declare(&next.kind)
        {
            self.advance()?;
            self.skip_ts_ambient_declaration()?;
            return Ok(true);
        }

        // 1b. `namespace Name { ... }` (type-only / ambient TypeScript namespace).
        if self.is_ts_contextual("namespace")
            && let Some(next) = self.peek_next_div_token()
            && !next.line_terminator_before
            && matches!(next.kind, TokenKind::Identifier(_))
        {
            self.advance()?;
            self.skip_ts_ambient_declaration()?;
            return Ok(true);
        }

        // 2. `interface Name<T> extends Base { ... }`
        if self.is_ts_contextual("interface")
            && let Some(next) = self.peek_next_div_token()
            && !next.line_terminator_before
            && matches!(next.kind, TokenKind::Identifier(_))
        {
            self.parse_ts_interface_declaration()?;
            return Ok(true);
        }

        // 3. `type Alias<T> = Type;`
        if self.is_ts_contextual("type")
            && let Some(next) = self.peek_next_div_token()
            && !next.line_terminator_before
            && matches!(next.kind, TokenKind::Identifier(_))
            && self.ts_type_alias_ahead()
        {
            self.parse_ts_type_alias_declaration()?;
            return Ok(true);
        }

        // 4. `const enum Name { ... }` (compile-time constant table, 0 heap objects!)
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Const))
            && let Some(next) = self.peek_next_div_token()
            && !next.line_terminator_before
            && matches!(next.kind, TokenKind::Keyword(Keyword::Enum))
        {
            self.advance()?; // `const`
            self.parse_ts_enum_declaration(true)?;
            return Ok(true);
        }

        // 5. `enum Name { ... }`
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Enum)) {
            self.parse_ts_enum_declaration(false)?;
            return Ok(true);
        }

        // 6. `abstract class Name ...` -> `class Name ...`
        if self.is_ts_contextual("abstract")
            && let Some(next) = self.peek_next_div_token()
            && !next.line_terminator_before
            && matches!(next.kind, TokenKind::Keyword(Keyword::Class))
        {
            self.advance()?; // consume `abstract`
            self.parse_class_declaration()?;
            return Ok(true);
        }

        // 7. Bodyless function overload signature: `[async] function [*] Name[<T>](...): R;`
        if self.ts_function_overload_ahead() {
            self.skip_ts_function_overload()?;
            return Ok(true);
        }

        Ok(false)
    }

    fn can_follow_ts_declare(&self, kind: &TokenKind<'source>) -> bool {
        match kind {
            TokenKind::Keyword(
                Keyword::Var
                | Keyword::Let
                | Keyword::Const
                | Keyword::Function
                | Keyword::Class
                | Keyword::Enum,
            ) => true,
            TokenKind::Identifier(id) if !id.has_escape => matches!(
                id.raw,
                "type" | "interface" | "namespace" | "module" | "global" | "async" | "abstract"
            ),
            _ => false,
        }
    }

    fn ts_type_alias_ahead(&self) -> bool {
        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.end);
        let Ok(name_tok) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return false;
        };
        if name_tok.line_terminator_before || !matches!(name_tok.kind, TokenKind::Identifier(_)) {
            return false;
        }
        let Ok(after_name) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return false;
        };
        matches!(
            after_name.kind,
            TokenKind::Punctuator(Punctuator::Equal | Punctuator::Less)
        )
    }

    /// Parses `interface Name<T> extends Foo { a: number; b: number; ... }` and
    /// records its full ordered field schema in `self.ts_env.interfaces`.
    pub(in crate::engine::compiler) fn parse_ts_interface_declaration(
        &mut self,
    ) -> Result<(), Error> {
        let iface_start = self.current().span.start;
        let iface_byte_offset = iface_start.byte_offset;
        self.advance()?; // `interface`
        let TokenKind::Identifier(id) = self.current().kind else {
            return Err(self.syntax_here("interface name expected"));
        };
        #[cfg(feature = "ui")]
        let iface_name_str = if self.ui_mode {
            self.identifier_text(&id).into_owned()
        } else {
            String::new()
        };
        let iface_name = self.intern_identifier(&id);
        self.advance()?;
        #[cfg(feature = "ui")]
        let mut ui_type_params = Vec::new();
        if self.is_punctuator(Punctuator::Less) {
            self.parse_ts_type_parameters()?;
            #[cfg(feature = "ui")]
            if self.ui_mode {
                ui_type_params = core::mem::take(&mut self.ui_meta.last_type_params);
            }
        }
        // Optional `extends Base1, Base2<T>`
        let mut combined_fields: Option<Vec<(Box<str>, TsFieldType)>> = Some(Vec::new());
        #[cfg(feature = "ui")]
        let mut ui_extends = Vec::new();
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Extends)) {
            self.advance()?;
            loop {
                let base_hint = self.parse_ts_type_reference_or_primary()?;
                #[cfg(feature = "ui")]
                if self.ui_mode
                    && let Some(ext_ty) = self.ui_meta.last_parsed_type.take()
                {
                    ui_extends.push(ext_ty);
                }
                match (&mut combined_fields, base_hint) {
                    (Some(acc), TsTypeHint::Struct(base_id)) => {
                        let base_fields = self.ts_env.schemas[base_id as usize].fields.clone();
                        for (k, t) in base_fields.iter() {
                            if let Some(existing) = acc.iter_mut().find(|(ek, _)| ek == k) {
                                existing.1 = *t;
                            } else {
                                acc.push((k.clone(), *t));
                            }
                        }
                    }
                    _ => combined_fields = None,
                }
                if !self.consume_punctuator(Punctuator::Comma)? {
                    break;
                }
            }
        }
        let body_fields = self.parse_ts_object_type_fields()?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            let members = core::mem::take(&mut self.ui_meta.last_object_members);
            let end_pos = self.current().span.start;
            let exported = self.module_declaration_export
                != crate::engine::compiler::parser::context::ModuleDeclarationExport::None;
            self.ui_meta
                .interfaces
                .push(crate::engine::compiler::ui::front_end::UiInterfaceDecl {
                    name: iface_name_str,
                    name_id: iface_name,
                    type_params: ui_type_params,
                    extends: ui_extends,
                    members,
                    exported,
                    span: crate::engine::compiler::lexer::Span::new(iface_start, end_pos),
                });
        }
        let overflow_count = self.ts_env.last_overflow_field_count;
        if let (Some(mut fields), Some(body)) = (combined_fields, body_fields) {
            for (k, t) in body {
                if let Some(existing) = fields.iter_mut().find(|(ek, _)| *ek == k) {
                    existing.1 = t;
                } else {
                    fields.push((k, t));
                }
            }
            if fields.len() > oxide_core::bytecode::MAX_PACKED_FIELDS {
                self.ts_env.oversized_interfaces.push((
                    iface_name,
                    iface_byte_offset,
                    fields.len(),
                ));
            } else if let Some(schema_id) = self.ts_env.register_schema(fields) {
                self.ts_env.interfaces.insert(iface_name, schema_id);
            }
        } else if overflow_count > oxide_core::bytecode::MAX_PACKED_FIELDS {
            self.ts_env
                .oversized_interfaces
                .push((iface_name, iface_byte_offset, overflow_count));
        }
        Ok(())
    }

    /// Parses `type Alias<T> = Type;` and records `TsTypeHint` in `self.ts_env.aliases`.
    pub(in crate::engine::compiler) fn parse_ts_type_alias_declaration(
        &mut self,
    ) -> Result<(), Error> {
        let alias_start = self.current().span.start;
        self.advance()?; // `type`
        let TokenKind::Identifier(id) = self.current().kind else {
            return Err(self.syntax_here("type alias name expected"));
        };
        #[cfg(feature = "ui")]
        let alias_name_str = if self.ui_mode {
            self.identifier_text(&id).into_owned()
        } else {
            String::new()
        };
        let alias_name = self.intern_identifier(&id);
        #[cfg(feature = "ui")]
        let mut ui_type_params = Vec::new();
        let has_generics = {
            self.advance()?;
            if self.is_punctuator(Punctuator::Less) {
                self.parse_ts_type_parameters()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    ui_type_params = core::mem::take(&mut self.ui_meta.last_type_params);
                }
                true
            } else {
                false
            }
        };
        self.expect_punctuator(Punctuator::Equal)?;
        let hint = self.parse_ts_type()?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            let end_pos = self.current().span.start;
            let sp = crate::engine::compiler::lexer::Span::new(alias_start, end_pos);
            let ty = self.ui_meta.last_parsed_type.take().unwrap_or(
                crate::engine::compiler::ui::front_end::UiTypeExpr::Unknown(sp),
            );
            let exported = self.module_declaration_export
                != crate::engine::compiler::parser::context::ModuleDeclarationExport::None;
            self.ui_meta.type_aliases.push(
                crate::engine::compiler::ui::front_end::UiTypeAliasDecl {
                    name: alias_name_str,
                    name_id: alias_name,
                    type_params: ui_type_params,
                    ty,
                    exported,
                    span: sp,
                },
            );
        }
        #[cfg(not(feature = "ui"))]
        let _ = alias_start;
        if !has_generics && hint != TsTypeHint::Unknown {
            self.ts_env.aliases.insert(alias_name, hint);
        }
        self.consume_statement_terminator()
    }

    /// Parses `const enum Name { ... }` (zero-allocation compile-time constant table)
    /// or runtime `enum Name { ... }` (compact IIFE-free object initialization).
    pub(in crate::engine::compiler) fn parse_ts_enum_declaration(
        &mut self,
        is_const_enum: bool,
    ) -> Result<(), Error> {
        let enum_span = self.current().span;
        self.advance()?; // `enum`
        let token = *self.current();
        let TokenKind::Identifier(identifier) = token.kind else {
            return Err(self.syntax_here("enum name expected"));
        };
        self.validate_identifier_reservation(
            &identifier,
            token.span,
            self.current_ir().strict,
            IdentifierContext::Variable,
        )?;
        let enum_name = self.intern_identifier(&identifier);
        self.advance()?;
        self.expect_punctuator(Punctuator::LeftBrace)?;

        if is_const_enum {
            let mut table = FxHashMap::default();
            #[cfg(feature = "ui")]
            let mut ui_members = Vec::new();
            let mut next_int: Option<i32> = Some(0);
            while !self.is_punctuator(Punctuator::RightBrace) {
                let member_name = self.parse_ts_enum_member_name()?;
                let val = if self.consume_punctuator(Punctuator::Equal)? {
                    let v = self.parse_ts_const_enum_value(&table)?;
                    next_int = match &v {
                        TsConstEnumMember::Int(n) => n.checked_add(1),
                        _ => None,
                    };
                    v
                } else if let Some(n) = next_int {
                    next_int = n.checked_add(1);
                    TsConstEnumMember::Int(n)
                } else {
                    return Err(self.syntax_here("const enum member requires an initializer"));
                };
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let uv = match &val {
                        TsConstEnumMember::Int(i) => {
                            crate::engine::compiler::ui::front_end::UiEnumMemberVal::Int(*i)
                        }
                        TsConstEnumMember::Float(f) => {
                            crate::engine::compiler::ui::front_end::UiEnumMemberVal::Float(*f)
                        }
                        TsConstEnumMember::String(s) => {
                            crate::engine::compiler::ui::front_end::UiEnumMemberVal::String(
                                s.to_utf8_lossy(),
                            )
                        }
                    };
                    ui_members.push((member_name.clone(), uv));
                }
                table.insert(member_name, val);
                if !self.consume_punctuator(Punctuator::Comma)? {
                    break;
                }
            }
            let end_pos = self.current().span.end;
            self.expect_punctuator(Punctuator::RightBrace)?;
            #[cfg(feature = "ui")]
            if self.ui_mode {
                let exported = self.module_declaration_export
                    != crate::engine::compiler::parser::context::ModuleDeclarationExport::None;
                self.ui_meta
                    .enums
                    .push(crate::engine::compiler::ui::front_end::UiEnumDecl {
                        name: self.names.name(enum_name).to_owned(),
                        name_id: enum_name,
                        is_const: true,
                        members: ui_members,
                        exported,
                        span: crate::engine::compiler::lexer::Span::new(enum_span.start, end_pos),
                    });
            }
            #[cfg(not(feature = "ui"))]
            let _ = end_pos;
            self.ts_env.const_enums.insert(enum_name, table);
            return Ok(());
        }

        // Runtime `enum Name { ... }`: bind `let Name = {};` and populate own properties.
        self.register_lexical_binding(enum_name, token.span, enum_span, false, false)?;
        self.emit_instruction(Instruction::Object)?;
        #[cfg(feature = "ui")]
        let mut ui_members = Vec::new();
        let mut next_int: Option<i32> = Some(0);
        while !self.is_punctuator(Punctuator::RightBrace) {
            let member_name = self.parse_ts_enum_member_name()?;
            let key_const = self.add_constant(IrConstant::Primitive(Value::String(
                JsString::try_from_utf8(&member_name)?,
            )))?;
            self.emit_instruction(Instruction::Dup)?;
            if self.consume_punctuator(Punctuator::Equal)? {
                // Track auto-increment when literal integer is written; otherwise general expr.
                if let TokenKind::Number(num) = self.current().kind {
                    let num_span = self.current().span;
                    let parsed = parse_number(&num).map_err(|msg| Error::syntax(msg, num_span))?;
                    self.advance()?;
                    match parsed {
                        Value::Int(i) => {
                            next_int = i.checked_add(1);
                            #[cfg(feature = "ui")]
                            if self.ui_mode {
                                ui_members.push((
                                    member_name.clone(),
                                    crate::engine::compiler::ui::front_end::UiEnumMemberVal::Int(i),
                                ));
                            }
                            self.emit_instruction(Instruction::PushI32(i))?;
                        }
                        Value::Float(f) => {
                            next_int = None;
                            #[cfg(feature = "ui")]
                            if self.ui_mode {
                                ui_members.push((
                                    member_name.clone(),
                                    crate::engine::compiler::ui::front_end::UiEnumMemberVal::Float(
                                        f,
                                    ),
                                ));
                            }
                            let c = self.add_constant(IrConstant::Primitive(Value::Float(f)))?;
                            self.emit(IrOp::PushConstant(c))?;
                        }
                        _ => unreachable!(),
                    }
                } else if let TokenKind::String(_) = self.current().kind {
                    next_int = None;
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        let s = self.decode_string_literal(self.current().span)?;
                        ui_members.push((
                            member_name.clone(),
                            crate::engine::compiler::ui::front_end::UiEnumMemberVal::String(
                                s.to_utf8_lossy(),
                            ),
                        ));
                    }
                    self.parse_assignment()?;
                } else {
                    next_int = None;
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        ui_members.push((
                            member_name.clone(),
                            crate::engine::compiler::ui::front_end::UiEnumMemberVal::Dynamic,
                        ));
                    }
                    self.parse_assignment()?;
                }
            } else if let Some(n) = next_int {
                next_int = n.checked_add(1);
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    ui_members.push((
                        member_name.clone(),
                        crate::engine::compiler::ui::front_end::UiEnumMemberVal::Int(n),
                    ));
                }
                self.emit_instruction(Instruction::PushI32(n))?;
            } else {
                return Err(self.syntax_here("enum member must have initializer"));
            }
            self.emit_instruction(Instruction::DefineField(key_const))?;
            if !self.consume_punctuator(Punctuator::Comma)? {
                break;
            }
        }
        let end_pos = self.current().span.end;
        self.expect_punctuator(Punctuator::RightBrace)?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            let exported = self.module_declaration_export
                != crate::engine::compiler::parser::context::ModuleDeclarationExport::None;
            self.ui_meta
                .enums
                .push(crate::engine::compiler::ui::front_end::UiEnumDecl {
                    name: self.names.name(enum_name).to_owned(),
                    name_id: enum_name,
                    is_const: false,
                    members: ui_members,
                    exported,
                    span: crate::engine::compiler::lexer::Span::new(enum_span.start, end_pos),
                });
        }
        #[cfg(not(feature = "ui"))]
        let _ = end_pos;
        self.emit_identifier(enum_name, token.span, IdentifierAccess::Initialize)?;
        Ok(())
    }

    fn parse_ts_enum_member_name(&mut self) -> Result<String, Error> {
        match self.current().kind {
            TokenKind::Identifier(id) => {
                let text = self.identifier_text(&id).into_owned();
                self.advance()?;
                Ok(text)
            }
            TokenKind::String(_) => {
                let s = self.decode_string_literal(self.current().span)?;
                self.advance()?;
                Ok(s.to_utf8_lossy())
            }
            TokenKind::Keyword(kw) => {
                let text = kw.as_str().to_owned();
                self.advance()?;
                Ok(text)
            }
            _ => Err(self.syntax_here("enum member name expected")),
        }
    }

    fn parse_ts_const_enum_value(
        &mut self,
        table: &FxHashMap<String, TsConstEnumMember>,
    ) -> Result<TsConstEnumMember, Error> {
        let neg = self.consume_punctuator(Punctuator::Minus)?;
        if !neg && self.consume_punctuator(Punctuator::Plus)? {
            // unary `+`
        }
        match self.current().kind {
            TokenKind::Number(num) => {
                let span = self.current().span;
                let parsed = parse_number(&num).map_err(|msg| Error::syntax(msg, span))?;
                self.advance()?;
                Ok(match parsed {
                    Value::Int(i) => {
                        if neg {
                            i.checked_neg().map_or_else(
                                || TsConstEnumMember::Float(-(i as f64)),
                                TsConstEnumMember::Int,
                            )
                        } else {
                            TsConstEnumMember::Int(i)
                        }
                    }
                    Value::Float(f) => TsConstEnumMember::Float(if neg { -f } else { f }),
                    _ => unreachable!(),
                })
            }
            TokenKind::String(_) if !neg => {
                let s = self.decode_string_literal(self.current().span)?;
                self.advance()?;
                Ok(TsConstEnumMember::String(s))
            }
            TokenKind::Identifier(id) => {
                let name = self.identifier_text(&id).into_owned();
                self.advance()?;
                if let Some(existing) = table.get(&name) {
                    match (neg, existing) {
                        (false, v) => Ok(v.clone()),
                        (true, TsConstEnumMember::Int(i)) => Ok(TsConstEnumMember::Int(-i)),
                        (true, TsConstEnumMember::Float(f)) => Ok(TsConstEnumMember::Float(-f)),
                        _ => Err(self.syntax_here("invalid unary '-' on string const enum member")),
                    }
                } else {
                    Err(self.syntax_here("unsupported const enum initializer"))
                }
            }
            _ => Err(self.syntax_here("constant expression expected in const enum")),
        }
    }

    /// Skips an ambient `declare ...` statement without emitting any bytecode.
    fn skip_ts_ambient_declaration(&mut self) -> Result<(), Error> {
        // Consume balanced braces/parens until statement terminator or closing `}` of block/class/interface.
        if self.is_ts_contextual("interface") {
            return self.parse_ts_interface_declaration();
        }
        if self.is_ts_contextual("type") {
            return self.parse_ts_type_alias_declaration();
        }
        let mut depth = 0u32;
        let mut ended_with_block = false;
        while !self.at_eof() {
            match self.current().kind {
                TokenKind::Punctuator(
                    Punctuator::LeftBrace | Punctuator::LeftParen | Punctuator::LeftBracket,
                ) => {
                    depth += 1;
                    self.advance()?;
                }
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    self.advance()?;
                    if depth == 0 {
                        ended_with_block = true;
                        break;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightParen | Punctuator::RightBracket) => {
                    depth = depth.saturating_sub(1);
                    self.advance()?;
                }
                TokenKind::Punctuator(Punctuator::Semicolon) if depth == 0 => {
                    self.advance()?;
                    return Ok(());
                }
                _ => {
                    self.advance()?;
                    if depth == 0 && self.current().line_terminator_before {
                        return Ok(());
                    }
                }
            }
        }
        if !ended_with_block {
            let _ = self.consume_punctuator(Punctuator::Semicolon)?;
        }
        Ok(())
    }

    /// Consumes a single `>` from `<...>`, splitting `>>`, `>>>`, or `>=` via `lexer.seek`
    /// when nested generic brackets close together (`Array<Box<number>>`).
    pub(in crate::engine::compiler) fn expect_ts_greater(&mut self) -> Result<(), Error> {
        let span = self.current().span;
        match self.current().kind {
            TokenKind::Punctuator(Punctuator::Greater) => {
                self.advance()?;
                Ok(())
            }
            TokenKind::Punctuator(
                Punctuator::ShiftRight
                | Punctuator::UnsignedShiftRight
                | Punctuator::GreaterEqual
                | Punctuator::ShiftRightAssign
                | Punctuator::UnsignedShiftRightAssign,
            ) => {
                let next_pos = Position {
                    byte_offset: span.start.byte_offset + 1,
                    line: span.start.line,
                    column: span.start.column + 1,
                };
                self.lexer.seek(next_pos);
                self.previous_end = Some(next_pos.byte_offset);
                let tok = self
                    .lexer
                    .next_token()
                    .map_err(crate::engine::compiler::parser::diagnostics::lex_error)?;
                self.token = tok;
                self.token_context = (self.lexer.context(), LexicalGoal::Div);
                Ok(())
            }
            _ => Err(self.syntax_here("expecting '>' in TypeScript type")),
        }
    }

    pub(in crate::engine::compiler) fn at_ts_greater(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Punctuator(
                Punctuator::Greater
                    | Punctuator::ShiftRight
                    | Punctuator::UnsignedShiftRight
                    | Punctuator::GreaterEqual
            )
        )
    }

    /// Parses `<T, const U extends Foo = Default, ...>`.
    pub(in crate::engine::compiler) fn parse_ts_type_parameters(&mut self) -> Result<(), Error> {
        self.expect_punctuator(Punctuator::Less)?;
        #[cfg(feature = "ui")]
        let mut ui_params = Vec::new();
        while !self.at_ts_greater() {
            if matches!(
                self.current().kind,
                TokenKind::Keyword(Keyword::In | Keyword::Const)
            ) || self.is_ts_contextual("out")
            {
                self.advance()?;
            }
            if matches!(self.current().kind, TokenKind::Keyword(Keyword::Const)) {
                self.advance()?;
            }
            #[cfg(feature = "ui")]
            let mut param_name = String::new();
            match self.current().kind {
                TokenKind::Identifier(id) => {
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        param_name = self.identifier_text(&id).into_owned();
                    }
                    let _ = id;
                    self.advance()?;
                }
                _ => return Err(self.syntax_here("type parameter name expected")),
            }
            #[cfg(feature = "ui")]
            let mut constraint = None;
            if matches!(self.current().kind, TokenKind::Keyword(Keyword::Extends)) {
                self.advance()?;
                self.parse_ts_type()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    constraint = self.ui_meta.last_parsed_type.take();
                }
            }
            #[cfg(feature = "ui")]
            let mut default = None;
            if self.consume_punctuator(Punctuator::Equal)? {
                self.parse_ts_type()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    default = self.ui_meta.last_parsed_type.take();
                }
            }
            #[cfg(feature = "ui")]
            if self.ui_mode {
                ui_params.push(crate::engine::compiler::ui::front_end::UiTypeParam {
                    name: param_name,
                    constraint,
                    default,
                });
            }
            if !self.consume_punctuator(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_ts_greater()?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            self.ui_meta.last_type_params = ui_params;
        }
        Ok(())
    }

    /// Parses `<Type1, Type2, ...>`.
    pub(in crate::engine::compiler) fn parse_ts_type_arguments(&mut self) -> Result<(), Error> {
        let _ = self.parse_ts_type_arguments_first()?;
        Ok(())
    }

    /// Parses `<Type1, Type2, ...>` and returns the `TsTypeHint` of the first type argument.
    fn parse_ts_type_arguments_first(&mut self) -> Result<TsTypeHint, Error> {
        self.expect_punctuator(Punctuator::Less)?;
        let mut first = TsTypeHint::Unknown;
        #[cfg(feature = "ui")]
        let mut ui_args = Vec::new();
        let mut idx = 0usize;
        while !self.at_ts_greater() {
            let arg_start = self.current().span.start;
            let h = self.parse_ts_type()?;
            #[cfg(feature = "ui")]
            if self.ui_mode {
                let end_pos = self.current().span.start;
                let sp = crate::engine::compiler::lexer::Span::new(arg_start, end_pos);
                let ty = self.ui_meta.last_parsed_type.take().unwrap_or(
                    crate::engine::compiler::ui::front_end::UiTypeExpr::Unknown(sp),
                );
                ui_args.push(ty);
            }
            #[cfg(not(feature = "ui"))]
            let _ = arg_start;
            if idx == 0 {
                first = h;
            }
            idx += 1;
            if !self.consume_punctuator(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_ts_greater()?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            self.ui_meta.last_type_args = ui_args;
        }
        Ok(first)
    }

    /// Parses any TypeScript type expression and returns its `TsTypeHint`.
    pub(in crate::engine::compiler) fn parse_ts_type(&mut self) -> Result<TsTypeHint, Error> {
        let type_start = self.current().span.start;
        // Leading `asserts x is T` or `x is T` type predicates in return positions:
        if self.is_ts_contextual("asserts")
            && let Some(next) = self.peek_next_div_token()
            && !next.line_terminator_before
            && matches!(
                next.kind,
                TokenKind::Identifier(_) | TokenKind::Keyword(Keyword::This)
            )
        {
            self.advance()?; // `asserts`
            self.advance()?; // `x` or `this`
            if self.is_ts_contextual("is") {
                self.advance()?;
                let _ = self.parse_ts_type()?;
            }
            #[cfg(feature = "ui")]
            if self.ui_mode {
                let sp = crate::engine::compiler::lexer::Span::new(
                    type_start,
                    self.current().span.start,
                );
                self.ui_meta.last_parsed_type =
                    Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Void(sp));
            }
            #[cfg(not(feature = "ui"))]
            let _ = type_start;
            return Ok(TsTypeHint::Primitive);
        }

        let hint = self.parse_ts_union_or_intersection_type()?;

        // Type predicate `param is Foo` -> returns boolean (`Primitive`)!
        if self.is_ts_contextual("is") && !self.current().line_terminator_before {
            self.advance()?;
            let _ = self.parse_ts_type()?;
            #[cfg(feature = "ui")]
            if self.ui_mode {
                let sp = crate::engine::compiler::lexer::Span::new(
                    type_start,
                    self.current().span.start,
                );
                self.ui_meta.last_parsed_type = Some(
                    crate::engine::compiler::ui::front_end::UiTypeExpr::Boolean(sp),
                );
            }
            return Ok(TsTypeHint::Primitive);
        }

        // Conditional type `T extends U ? X : Y`
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Extends)) {
            self.advance()?;
            let _ = self.parse_ts_union_or_intersection_type()?;
            self.expect_punctuator(Punctuator::Question)?;
            let t_true = self.parse_ts_type()?;
            self.expect_punctuator(Punctuator::Colon)?;
            let t_false = self.parse_ts_type()?;
            #[cfg(feature = "ui")]
            if self.ui_mode {
                let end = self.current().span.start;
                let sp = crate::engine::compiler::lexer::Span::new(type_start, end);
                let raw = self.lexer.source()[type_start.byte_offset..end.byte_offset]
                    .trim()
                    .to_owned();
                self.ui_meta.last_parsed_type =
                    Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Other {
                        raw,
                        span: sp,
                    });
            }
            return Ok(Self::merge_ts_hints(t_true, t_false));
        }

        #[cfg(not(feature = "ui"))]
        let _ = type_start;
        Ok(hint)
    }

    fn merge_ts_hints(a: TsTypeHint, b: TsTypeHint) -> TsTypeHint {
        if a == b {
            return a;
        }
        if a.is_guaranteed_primitive() && b.is_guaranteed_primitive() {
            return TsTypeHint::Primitive;
        }
        match (a, b) {
            (TsTypeHint::Struct(id) | TsTypeHint::NullableStruct(id), TsTypeHint::Primitive)
            | (TsTypeHint::Primitive, TsTypeHint::Struct(id) | TsTypeHint::NullableStruct(id)) => {
                TsTypeHint::NullableStruct(id)
            }
            (TsTypeHint::Struct(s1), TsTypeHint::Struct(s2)) => TsTypeHint::StructUnion {
                ids: [s1, s2, 0, 0],
                len: 2,
            },
            (TsTypeHint::StructUnion { mut ids, len }, TsTypeHint::Struct(s))
            | (TsTypeHint::Struct(s), TsTypeHint::StructUnion { mut ids, len }) => {
                let n = usize::from(len).min(ids.len());
                if ids[..n].contains(&s) {
                    TsTypeHint::StructUnion { ids, len }
                } else if n < ids.len() {
                    ids[n] = s;
                    TsTypeHint::StructUnion {
                        ids,
                        len: (n + 1) as u8,
                    }
                } else {
                    TsTypeHint::Unknown
                }
            }
            (TsTypeHint::StructUnion { ids, len }, TsTypeHint::Primitive)
            | (TsTypeHint::Primitive, TsTypeHint::StructUnion { ids, len }) => {
                TsTypeHint::StructUnion { ids, len }
            }
            (TsTypeHint::Shared, TsTypeHint::Primitive)
            | (TsTypeHint::Primitive, TsTypeHint::Shared) => TsTypeHint::Shared,
            _ => TsTypeHint::Unknown,
        }
    }

    fn parse_ts_union_or_intersection_type(&mut self) -> Result<TsTypeHint, Error> {
        let ui_start = self.current().span.start;
        let _ = self.consume_punctuator(Punctuator::BitOr)?;
        let _ = self.consume_punctuator(Punctuator::BitAnd)?;
        let mut hint = self.parse_ts_postfix_type()?;
        #[cfg(feature = "ui")]
        let mut ui_cur = if self.ui_mode {
            self.ui_meta.last_parsed_type.take()
        } else {
            None
        };
        while matches!(
            self.current().kind,
            TokenKind::Punctuator(Punctuator::BitOr | Punctuator::BitAnd)
        ) {
            let is_union = self.is_punctuator(Punctuator::BitOr);
            self.advance()?;
            let rhs_start = self.current().span.start;
            let rhs = self.parse_ts_postfix_type()?;
            #[cfg(feature = "ui")]
            if self.ui_mode {
                let end = self.current().span.start;
                let sp = crate::engine::compiler::lexer::Span::new(ui_start, end);
                let rhs_sp = crate::engine::compiler::lexer::Span::new(rhs_start, end);
                let lhs_ty = ui_cur.take().unwrap_or(
                    crate::engine::compiler::ui::front_end::UiTypeExpr::Unknown(sp),
                );
                let rhs_ty = self.ui_meta.last_parsed_type.take().unwrap_or(
                    crate::engine::compiler::ui::front_end::UiTypeExpr::Unknown(rhs_sp),
                );
                ui_cur = Some(if is_union {
                    match lhs_ty {
                        crate::engine::compiler::ui::front_end::UiTypeExpr::Union(mut arms, _) => {
                            arms.push(rhs_ty);
                            crate::engine::compiler::ui::front_end::UiTypeExpr::Union(arms, sp)
                        }
                        other => crate::engine::compiler::ui::front_end::UiTypeExpr::Union(
                            vec![other, rhs_ty],
                            sp,
                        ),
                    }
                } else {
                    match lhs_ty {
                        crate::engine::compiler::ui::front_end::UiTypeExpr::Intersection(
                            mut arms,
                            _,
                        ) => {
                            arms.push(rhs_ty);
                            crate::engine::compiler::ui::front_end::UiTypeExpr::Intersection(
                                arms, sp,
                            )
                        }
                        other => crate::engine::compiler::ui::front_end::UiTypeExpr::Intersection(
                            vec![other, rhs_ty],
                            sp,
                        ),
                    }
                });
            }
            #[cfg(not(feature = "ui"))]
            let _ = rhs_start;
            hint = if is_union {
                Self::merge_ts_hints(hint, rhs)
            } else {
                match (hint, rhs) {
                    (TsTypeHint::Struct(a), TsTypeHint::Struct(b)) => {
                        let mut merged: Vec<(Box<str>, TsFieldType)> =
                            self.ts_env.schemas[a as usize].fields.to_vec();
                        for (k, t) in self.ts_env.schemas[b as usize].fields.iter() {
                            if let Some(existing) = merged.iter_mut().find(|(ek, _)| ek == k) {
                                existing.1 = *t;
                            } else {
                                merged.push((k.clone(), *t));
                            }
                        }
                        self.ts_env
                            .register_schema(merged)
                            .map_or(TsTypeHint::Unknown, TsTypeHint::Struct)
                    }
                    _ => TsTypeHint::Unknown,
                }
            };
        }
        #[cfg(feature = "ui")]
        if self.ui_mode {
            self.ui_meta.last_parsed_type = ui_cur;
        }
        #[cfg(not(feature = "ui"))]
        let _ = ui_start;
        Ok(hint)
    }

    fn parse_ts_postfix_type(&mut self) -> Result<TsTypeHint, Error> {
        let post_start = self.current().span.start;
        // Prefix type operators: `readonly`, `keyof`, `unique`, `infer`
        while self.is_ts_contextual("readonly")
            || self.is_ts_contextual("keyof")
            || self.is_ts_contextual("unique")
            || self.is_ts_contextual("infer")
        {
            let is_keyof = self.is_ts_contextual("keyof");
            let is_unique = self.is_ts_contextual("unique");
            self.advance()?;
            if is_keyof || is_unique {
                let _ = self.parse_ts_postfix_type()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let end = self.current().span.start;
                    let sp = crate::engine::compiler::lexer::Span::new(post_start, end);
                    let raw = self.lexer.source()[post_start.byte_offset..end.byte_offset]
                        .trim()
                        .to_owned();
                    self.ui_meta.last_parsed_type =
                        Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Other {
                            raw,
                            span: sp,
                        });
                }
                return Ok(TsTypeHint::Primitive);
            }
        }

        let mut hint = self.parse_ts_type_reference_or_primary()?;
        #[cfg(feature = "ui")]
        let mut ui_cur = if self.ui_mode {
            self.ui_meta.last_parsed_type.take()
        } else {
            None
        };

        // Array `T[]` or indexed access `T[K]` suffixes (when `[` is on the same line or type suffix).
        while self.is_punctuator(Punctuator::LeftBracket) && !self.current().line_terminator_before
        {
            self.advance()?;
            if self.consume_punctuator(Punctuator::RightBracket)? {
                // `T[]` is an Array heap object (`StructArray(id)` when `T` is a struct).
                hint = match hint {
                    TsTypeHint::Struct(id) => TsTypeHint::StructArray(id),
                    h if h.is_guaranteed_primitive() => TsTypeHint::PrimitiveArray,
                    _ => TsTypeHint::Array,
                };
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let end = self.current().span.start;
                    let sp = crate::engine::compiler::lexer::Span::new(post_start, end);
                    let elem = ui_cur.take().unwrap_or(
                        crate::engine::compiler::ui::front_end::UiTypeExpr::Unknown(sp),
                    );
                    ui_cur = Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Array {
                        elem: Box::new(elem),
                        span: sp,
                    });
                }
            } else {
                let _ = self.parse_ts_type()?;
                self.expect_punctuator(Punctuator::RightBracket)?;
                hint = TsTypeHint::Unknown;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let end = self.current().span.start;
                    let sp = crate::engine::compiler::lexer::Span::new(post_start, end);
                    let raw = self.lexer.source()[post_start.byte_offset..end.byte_offset]
                        .trim()
                        .to_owned();
                    ui_cur = Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Other {
                        raw,
                        span: sp,
                    });
                }
            }
        }

        #[cfg(feature = "ui")]
        if self.ui_mode {
            self.ui_meta.last_parsed_type = ui_cur;
        }
        #[cfg(not(feature = "ui"))]
        let _ = post_start;
        Ok(hint)
    }

    fn parse_ts_type_reference_or_primary(&mut self) -> Result<TsTypeHint, Error> {
        let prim_start = self.current().span.start;
        match &self.current().kind {
            // Parenthesized type `(A | B)` or function type `(x: number, y: string) => number`
            TokenKind::Punctuator(Punctuator::LeftParen) => {
                self.advance()?;
                // Scan balanced parens for either `(Type)` or `(params) => ReturnType`.
                if self.consume_punctuator(Punctuator::RightParen)? {
                    if self.consume_punctuator(Punctuator::Arrow)? {
                        let _ = self.parse_ts_type()?;
                    }
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        let sp = crate::engine::compiler::lexer::Span::new(
                            prim_start,
                            self.current().span.start,
                        );
                        self.ui_meta.last_parsed_type = Some(
                            crate::engine::compiler::ui::front_end::UiTypeExpr::Function {
                                span: sp,
                            },
                        );
                    }
                    return Ok(TsTypeHint::Unknown);
                }
                let inner = self.parse_ts_paren_or_fn_params()?;
                #[cfg(feature = "ui")]
                let inner_ui = if self.ui_mode {
                    self.ui_meta.last_parsed_type.take()
                } else {
                    None
                };
                if self.consume_punctuator(Punctuator::Arrow)? {
                    let _ = self.parse_ts_type()?;
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        let sp = crate::engine::compiler::lexer::Span::new(
                            prim_start,
                            self.current().span.start,
                        );
                        self.ui_meta.last_parsed_type = Some(
                            crate::engine::compiler::ui::front_end::UiTypeExpr::Function {
                                span: sp,
                            },
                        );
                    }
                    return Ok(TsTypeHint::Unknown);
                }
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    self.ui_meta.last_parsed_type = inner_ui;
                }
                Ok(inner)
            }
            // Generic function type `<T>(x: T) => T`
            TokenKind::Punctuator(Punctuator::Less) => {
                self.parse_ts_type_parameters()?;
                self.expect_punctuator(Punctuator::LeftParen)?;
                if !self.consume_punctuator(Punctuator::RightParen)? {
                    let _ = self.parse_ts_paren_or_fn_params()?;
                }
                self.expect_punctuator(Punctuator::Arrow)?;
                let _ = self.parse_ts_type()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let sp = crate::engine::compiler::lexer::Span::new(
                        prim_start,
                        self.current().span.start,
                    );
                    self.ui_meta.last_parsed_type = Some(
                        crate::engine::compiler::ui::front_end::UiTypeExpr::Function { span: sp },
                    );
                }
                Ok(TsTypeHint::Unknown)
            }
            // Constructor type `new <T>(...) => Instance`
            TokenKind::Keyword(Keyword::New) => {
                self.advance()?;
                if self.is_punctuator(Punctuator::Less) {
                    self.parse_ts_type_parameters()?;
                }
                self.expect_punctuator(Punctuator::LeftParen)?;
                if !self.consume_punctuator(Punctuator::RightParen)? {
                    let _ = self.parse_ts_paren_or_fn_params()?;
                }
                self.expect_punctuator(Punctuator::Arrow)?;
                let _ = self.parse_ts_type()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let sp = crate::engine::compiler::lexer::Span::new(
                        prim_start,
                        self.current().span.start,
                    );
                    self.ui_meta.last_parsed_type = Some(
                        crate::engine::compiler::ui::front_end::UiTypeExpr::Function { span: sp },
                    );
                }
                Ok(TsTypeHint::Unknown)
            }
            // Object type literal `{ a: number; b: number }`
            TokenKind::Punctuator(Punctuator::LeftBrace) => self.parse_ts_object_type_body(),
            // Tuple type `[number, string, ...boolean[]]`
            TokenKind::Punctuator(Punctuator::LeftBracket) => {
                self.advance()?;
                #[cfg(feature = "ui")]
                let mut elems = Vec::new();
                while !self.is_punctuator(Punctuator::RightBracket) {
                    let _ = self.consume_punctuator(Punctuator::Ellipsis)?;
                    // Optional tuple label `x?: Type` or `x: Type` (distinguish from unlabeled `number?`)
                    if matches!(self.current().kind, TokenKind::Identifier(_))
                        && let Some(next) = self.peek_next_div_token()
                    {
                        let is_label = match next.kind {
                            TokenKind::Punctuator(Punctuator::Colon) => true,
                            TokenKind::Punctuator(Punctuator::Question) => {
                                let mut lexer = self.lexer.clone();
                                lexer.seek(next.span.end);
                                matches!(
                                    self.probe_token(&mut lexer, LexicalGoal::Div),
                                    Ok(after_q)
                                        if matches!(
                                            after_q.kind,
                                            TokenKind::Punctuator(Punctuator::Colon)
                                        )
                                )
                            }
                            _ => false,
                        };
                        if is_label {
                            self.advance()?;
                            let _ = self.consume_punctuator(Punctuator::Question)?;
                            self.expect_punctuator(Punctuator::Colon)?;
                        }
                    }
                    let el_start = self.current().span.start;
                    let _ = self.parse_ts_type()?;
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        let el_sp = crate::engine::compiler::lexer::Span::new(
                            el_start,
                            self.current().span.start,
                        );
                        elems.push(self.ui_meta.last_parsed_type.take().unwrap_or(
                            crate::engine::compiler::ui::front_end::UiTypeExpr::Unknown(el_sp),
                        ));
                    }
                    #[cfg(not(feature = "ui"))]
                    let _ = el_start;
                    let _ = self.consume_punctuator(Punctuator::Question)?;
                    if !self.consume_punctuator(Punctuator::Comma)? {
                        break;
                    }
                }
                let end_pos = self.current().span.end;
                self.expect_punctuator(Punctuator::RightBracket)?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let sp = crate::engine::compiler::lexer::Span::new(prim_start, end_pos);
                    self.ui_meta.last_parsed_type =
                        Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Tuple {
                            elems,
                            span: sp,
                        });
                }
                #[cfg(not(feature = "ui"))]
                let _ = end_pos;
                Ok(TsTypeHint::Unknown)
            }
            // `typeof foo.bar`
            TokenKind::Keyword(Keyword::Typeof) => {
                self.advance()?;
                if matches!(
                    self.current().kind,
                    TokenKind::Identifier(_) | TokenKind::Keyword(Keyword::This)
                ) {
                    self.advance()?;
                    while self.consume_punctuator(Punctuator::Dot)? {
                        match self.current().kind {
                            TokenKind::Identifier(_) | TokenKind::Keyword(_) => self.advance()?,
                            _ => return Err(self.syntax_here("identifier expected after '.'")),
                        }
                    }
                    if self.is_punctuator(Punctuator::Less) {
                        self.parse_ts_type_arguments()?;
                    }
                }
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let end = self.current().span.start;
                    let sp = crate::engine::compiler::lexer::Span::new(prim_start, end);
                    let raw = self.lexer.source()[prim_start.byte_offset..end.byte_offset]
                        .trim()
                        .to_owned();
                    self.ui_meta.last_parsed_type =
                        Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Other {
                            raw,
                            span: sp,
                        });
                }
                Ok(TsTypeHint::Unknown)
            }
            // Keyword primitive/literal types: `void`, `null`, `true`, `false`, `this`, `const`
            TokenKind::Keyword(
                kw @ (Keyword::Void | Keyword::Null | Keyword::True | Keyword::False),
            ) => {
                let kw = *kw;
                let sp = self.current().span;
                self.advance()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    use crate::engine::compiler::ui::front_end::UiTypeExpr;
                    self.ui_meta.last_parsed_type = Some(match kw {
                        Keyword::Void => UiTypeExpr::Void(sp),
                        Keyword::Null => UiTypeExpr::Null(sp),
                        Keyword::True => UiTypeExpr::BoolLit(true, sp),
                        Keyword::False => UiTypeExpr::BoolLit(false, sp),
                        _ => unreachable!(),
                    });
                }
                #[cfg(not(feature = "ui"))]
                let _ = (kw, sp);
                Ok(TsTypeHint::Primitive)
            }
            TokenKind::Keyword(Keyword::This | Keyword::Const) => {
                let sp = self.current().span;
                self.advance()?;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let raw =
                        self.lexer.source()[sp.start.byte_offset..sp.end.byte_offset].to_owned();
                    self.ui_meta.last_parsed_type =
                        Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Other {
                            raw,
                            span: sp,
                        });
                }
                #[cfg(not(feature = "ui"))]
                let _ = sp;
                Ok(TsTypeHint::Unknown)
            }
            // Numeric / negative numeric / string / template literal types -> `Primitive`!
            TokenKind::Number(num) => {
                let sp = self.current().span;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let parsed = parse_number(num).map_err(|msg| Error::syntax(msg, sp))?;
                    let n = match parsed {
                        Value::Int(i) => f64::from(i),
                        Value::Float(f) => f,
                        _ => 0.0,
                    };
                    self.ui_meta.last_parsed_type =
                        Some(crate::engine::compiler::ui::front_end::UiTypeExpr::NumberLit(n, sp));
                }
                #[cfg(not(feature = "ui"))]
                let _ = (num, sp);
                self.advance()?;
                Ok(TsTypeHint::Primitive)
            }
            TokenKind::String(_) => {
                let sp = self.current().span;
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let s = self.decode_string_literal(sp)?.to_utf8_lossy();
                    self.ui_meta.last_parsed_type =
                        Some(crate::engine::compiler::ui::front_end::UiTypeExpr::StringLit(s, sp));
                }
                #[cfg(not(feature = "ui"))]
                let _ = sp;
                self.advance()?;
                Ok(TsTypeHint::Primitive)
            }
            TokenKind::Punctuator(op @ (Punctuator::Minus | Punctuator::Plus)) => {
                let neg = *op == Punctuator::Minus;
                self.advance()?;
                if let TokenKind::Number(num) = self.current().kind {
                    let num_sp = self.current().span;
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        let parsed =
                            parse_number(&num).map_err(|msg| Error::syntax(msg, num_sp))?;
                        let mut n = match parsed {
                            Value::Int(i) => f64::from(i),
                            Value::Float(f) => f,
                            _ => 0.0,
                        };
                        if neg {
                            n = -n;
                        }
                        let sp = crate::engine::compiler::lexer::Span::new(prim_start, num_sp.end);
                        self.ui_meta.last_parsed_type = Some(
                            crate::engine::compiler::ui::front_end::UiTypeExpr::NumberLit(n, sp),
                        );
                    }
                    #[cfg(not(feature = "ui"))]
                    let _ = (neg, num, num_sp);
                    self.advance()?;
                    Ok(TsTypeHint::Primitive)
                } else {
                    Err(self.syntax_here("number expected in literal type"))
                }
            }
            TokenKind::Template(part) => {
                let kind = part.kind;
                self.advance()?;
                if kind == TemplatePartKind::Head {
                    loop {
                        let _ = self.parse_ts_type()?;
                        if !self.is_punctuator(Punctuator::RightBrace) {
                            return Err(self.syntax_here("expecting '}' in template type"));
                        }
                        let cont = self
                            .lexer
                            .next_token_with_goal(LexicalGoal::TemplateContinuation)
                            .map_err(crate::engine::compiler::parser::diagnostics::lex_error)?;
                        self.token = cont;
                        self.token_context =
                            (self.lexer.context(), LexicalGoal::TemplateContinuation);
                        match self.current().kind {
                            TokenKind::Template(tp) if tp.kind == TemplatePartKind::Middle => {
                                self.advance()?;
                            }
                            TokenKind::Template(tp) if tp.kind == TemplatePartKind::Tail => {
                                self.advance()?;
                                break;
                            }
                            _ => return Err(self.syntax_here("malformed template literal type")),
                        }
                    }
                }
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let end = self.current().span.start;
                    let sp = crate::engine::compiler::lexer::Span::new(prim_start, end);
                    self.ui_meta.last_parsed_type = Some(
                        crate::engine::compiler::ui::front_end::UiTypeExpr::String(sp),
                    );
                }
                Ok(TsTypeHint::Primitive)
            }
            // Identifier type name: primitives (`number`, `boolean`, `string`, `bigint`,
            // `symbol`, `undefined`, `never`) or named `interface` / `type` alias / qualified `NS.Type<T>`!
            TokenKind::Identifier(id) => {
                let raw = id.raw;
                let has_escape = id.has_escape;
                let ident_copy = *id;
                #[cfg(feature = "ui")]
                let mut full_name = if self.ui_mode {
                    self.identifier_text(&ident_copy).into_owned()
                } else {
                    String::new()
                };
                self.advance()?;

                let mut qualified = false;
                while self.consume_punctuator(Punctuator::Dot)? {
                    qualified = true;
                    match self.current().kind {
                        TokenKind::Identifier(sub_id) => {
                            #[cfg(feature = "ui")]
                            if self.ui_mode {
                                full_name.push('.');
                                full_name.push_str(&self.identifier_text(&sub_id));
                            }
                            let _ = sub_id;
                            self.advance()?;
                        }
                        TokenKind::Keyword(kw) => {
                            #[cfg(feature = "ui")]
                            if self.ui_mode {
                                full_name.push('.');
                                full_name.push_str(kw.as_str());
                            }
                            let _ = kw;
                            self.advance()?;
                        }
                        _ => return Err(self.syntax_here("type member name expected")),
                    }
                }
                let mut has_type_args = false;
                let mut first_type_arg = TsTypeHint::Unknown;
                #[cfg(feature = "ui")]
                let mut ui_args = Vec::new();
                if self.is_punctuator(Punctuator::Less) {
                    has_type_args = true;
                    first_type_arg = self.parse_ts_type_arguments_first()?;
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        ui_args = core::mem::take(&mut self.ui_meta.last_type_args);
                    }
                }

                #[cfg(feature = "ui")]
                if self.ui_mode {
                    use crate::engine::compiler::ui::front_end::UiTypeExpr;
                    let end = self.current().span.start;
                    let sp = crate::engine::compiler::lexer::Span::new(prim_start, end);
                    self.ui_meta.last_parsed_type =
                        Some(if !qualified && !has_escape && !has_type_args {
                            match raw {
                                "number" | "f32" | "float32" => UiTypeExpr::Number(sp),
                                "boolean" => UiTypeExpr::Boolean(sp),
                                "string" => UiTypeExpr::String(sp),
                                "bigint" => UiTypeExpr::BigInt(sp),
                                "symbol" => UiTypeExpr::Symbol(sp),
                                "undefined" => UiTypeExpr::Undefined(sp),
                                "never" => UiTypeExpr::Never(sp),
                                "any" => UiTypeExpr::Any(sp),
                                "unknown" => UiTypeExpr::Unknown(sp),
                                "object" => UiTypeExpr::Ref {
                                    name: "object".to_owned(),
                                    args: Vec::new(),
                                    span: sp,
                                },
                                _ => UiTypeExpr::Ref {
                                    name: full_name,
                                    args: Vec::new(),
                                    span: sp,
                                },
                            }
                        } else {
                            UiTypeExpr::Ref {
                                name: full_name,
                                args: ui_args,
                                span: sp,
                            }
                        });
                }
                #[cfg(not(feature = "ui"))]
                let _ = prim_start;

                if !qualified && !has_escape && !has_type_args {
                    match raw {
                        "number" => return Ok(TsTypeHint::Number),
                        #[cfg(feature = "f32")]
                        "f32" | "float32" => return Ok(TsTypeHint::Float32),
                        #[cfg(not(feature = "f32"))]
                        "f32" | "float32" => return Ok(TsTypeHint::Number),
                        #[cfg(feature = "f32")]
                        "Float32Array" => return Ok(TsTypeHint::Float32Array),
                        "boolean" => return Ok(TsTypeHint::Bool),
                        "string" | "bigint" | "symbol" | "undefined" | "never" => {
                            return Ok(TsTypeHint::Primitive);
                        }
                        _ => {
                            let name_id = self.intern_identifier(&ident_copy);
                            if let Some(&schema_id) = self.ts_env.interfaces.get(&name_id) {
                                return Ok(TsTypeHint::Struct(schema_id));
                            }
                            if let Some(&hint) = self.ts_env.aliases.get(&name_id) {
                                return Ok(hint);
                            }
                            if let Some(members) = self.ts_env.const_enums.get(&name_id) {
                                let all_num = members.values().all(|m| {
                                    matches!(
                                        m,
                                        TsConstEnumMember::Int(_) | TsConstEnumMember::Float(_)
                                    )
                                });
                                return Ok(if all_num {
                                    TsTypeHint::Number
                                } else {
                                    TsTypeHint::Primitive
                                });
                            }
                        }
                    }
                } else if !qualified && !has_escape && matches!(raw, "Readonly" | "Required") {
                    return Ok(first_type_arg);
                } else if !qualified && !has_escape && raw == "Shared" {
                    return Ok(TsTypeHint::Shared);
                } else if !qualified && !has_escape && matches!(raw, "Array" | "ReadonlyArray") {
                    return Ok(match first_type_arg {
                        TsTypeHint::Struct(id) => TsTypeHint::StructArray(id),
                        h if h.is_guaranteed_primitive() => TsTypeHint::PrimitiveArray,
                        _ => TsTypeHint::Array,
                    });
                }
                Ok(TsTypeHint::Unknown)
            }
            _ => Err(self.syntax_here("TypeScript type expected")),
        }
    }

    /// Parses inside `(` ... `)` of either a parenthesized type `(A | B)` or
    /// function-type parameter list `(a: number, b?: string)`.
    fn parse_ts_paren_or_fn_params(&mut self) -> Result<TsTypeHint, Error> {
        let is_param_list = matches!(
            self.current().kind,
            TokenKind::Punctuator(Punctuator::Ellipsis)
        ) || (matches!(
            self.current().kind,
            TokenKind::Identifier(_) | TokenKind::Keyword(Keyword::This)
        ) && self.peek_next_div_token().is_some_and(|n| {
            matches!(
                n.kind,
                TokenKind::Punctuator(Punctuator::Colon | Punctuator::Question)
            )
        }));
        if !is_param_list {
            let inner = self.parse_ts_type()?;
            if self.consume_punctuator(Punctuator::Comma)? {
                while !self.is_punctuator(Punctuator::RightParen) {
                    self.parse_ts_fn_type_param()?;
                    if !self.consume_punctuator(Punctuator::Comma)? {
                        break;
                    }
                }
                self.expect_punctuator(Punctuator::RightParen)?;
                return Ok(TsTypeHint::Unknown);
            }
            self.expect_punctuator(Punctuator::RightParen)?;
            return Ok(inner);
        }
        while !self.is_punctuator(Punctuator::RightParen) {
            self.parse_ts_fn_type_param()?;
            if !self.consume_punctuator(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_punctuator(Punctuator::RightParen)?;
        Ok(TsTypeHint::Unknown)
    }

    fn parse_ts_fn_type_param(&mut self) -> Result<(), Error> {
        let _ = self.consume_punctuator(Punctuator::Ellipsis)?;
        match self.current().kind {
            TokenKind::Punctuator(Punctuator::LeftBrace | Punctuator::LeftBracket) => {
                self.skip_ts_balanced_brackets()?;
            }
            TokenKind::Identifier(_) | TokenKind::Keyword(_) => {
                self.advance()?;
            }
            _ => {}
        }
        let _ = self.consume_punctuator(Punctuator::Question)?;
        if self.consume_punctuator(Punctuator::Colon)? {
            let _ = self.parse_ts_type()?;
        }
        Ok(())
    }

    fn skip_ts_balanced_brackets(&mut self) -> Result<(), Error> {
        let mut depth = 0u32;
        loop {
            match self.current().kind {
                TokenKind::Punctuator(
                    Punctuator::LeftBrace | Punctuator::LeftBracket | Punctuator::LeftParen,
                ) => {
                    depth += 1;
                    self.advance()?;
                }
                TokenKind::Punctuator(
                    Punctuator::RightBrace | Punctuator::RightBracket | Punctuator::RightParen,
                ) => {
                    depth = depth.saturating_sub(1);
                    self.advance()?;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                TokenKind::Eof => return Err(self.syntax_here("unterminated TypeScript pattern")),
                _ => self.advance()?,
            }
        }
    }

    /// Parses `{ readonly a: number; b?: string; m(x: number): void; [k: string]: any }`.
    /// Registers a `TsStructSchema` and returns `TsTypeHint::Struct(id)` when
    /// all members are plain non-optional named data fields (`1..=16`).
    fn parse_ts_object_type_body(&mut self) -> Result<TsTypeHint, Error> {
        let obj_start = self.current().span.start;
        let fields = self.parse_ts_object_type_fields()?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            let members = core::mem::take(&mut self.ui_meta.last_object_members);
            let sp =
                crate::engine::compiler::lexer::Span::new(obj_start, self.current().span.start);
            self.ui_meta.last_parsed_type =
                Some(crate::engine::compiler::ui::front_end::UiTypeExpr::Object {
                    members,
                    span: sp,
                });
        }
        #[cfg(not(feature = "ui"))]
        let _ = obj_start;
        let Some(fields) = fields else {
            return Ok(TsTypeHint::Unknown);
        };
        Ok(self
            .ts_env
            .register_schema(fields)
            .map_or(TsTypeHint::Unknown, TsTypeHint::Struct))
    }

    #[allow(clippy::type_complexity)]
    fn parse_ts_object_type_fields(
        &mut self,
    ) -> Result<Option<Vec<(Box<str>, TsFieldType)>>, Error> {
        self.ts_env.last_overflow_field_count = 0;
        self.expect_punctuator(Punctuator::LeftBrace)?;
        let mut exact_fields: Option<Vec<(Box<str>, TsFieldType)>> = Some(Vec::new());
        #[cfg(feature = "ui")]
        let mut ui_members = Vec::new();
        let mut plain_field_count = 0usize;
        let mut had_non_plain = false;
        while !self.is_punctuator(Punctuator::RightBrace) {
            if self.at_eof() {
                return Err(self.syntax_here("unterminated TypeScript object type"));
            }
            if self.consume_punctuator(Punctuator::Semicolon)?
                || self.consume_punctuator(Punctuator::Comma)?
            {
                continue;
            }
            let member_start = self.current().span.start;
            // Mapped / index / call / construct signatures disable exact fixed-slot hint.
            if self.is_punctuator(Punctuator::LeftParen)
                || self.is_punctuator(Punctuator::Less)
                || matches!(self.current().kind, TokenKind::Keyword(Keyword::New))
            {
                exact_fields = None;
                if matches!(self.current().kind, TokenKind::Keyword(Keyword::New)) {
                    self.advance()?;
                }
                if self.is_punctuator(Punctuator::Less) {
                    self.parse_ts_type_parameters()?;
                }
                if self.is_punctuator(Punctuator::LeftParen) {
                    self.advance()?;
                    if !self.consume_punctuator(Punctuator::RightParen)? {
                        let _ = self.parse_ts_paren_or_fn_params()?;
                    }
                }
                if self.consume_punctuator(Punctuator::Colon)? {
                    let _ = self.parse_ts_type()?;
                }
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let sp = crate::engine::compiler::lexer::Span::new(
                        member_start,
                        self.current().span.start,
                    );
                    ui_members.push(
                        crate::engine::compiler::ui::front_end::UiObjectMember::NonPlain {
                            desc: "call or construct signature".to_owned(),
                            span: sp,
                        },
                    );
                }
                let _ = self.consume_punctuator(Punctuator::Semicolon)?;
                let _ = self.consume_punctuator(Punctuator::Comma)?;
                continue;
            }

            if self.is_punctuator(Punctuator::Plus) || self.is_punctuator(Punctuator::Minus) {
                exact_fields = None;
                self.advance()?;
            }
            let is_readonly = if self.is_ts_contextual("readonly") {
                self.advance()?;
                true
            } else {
                false
            };
            let mut is_accessor = false;
            if matches!(&self.current().kind, TokenKind::Identifier(id) if matches!(id.raw, "get" | "set"))
                && self.peek_next_div_token().is_some_and(|n| {
                    !matches!(
                        n.kind,
                        TokenKind::Punctuator(
                            Punctuator::Colon | Punctuator::Question | Punctuator::LeftParen
                        )
                    )
                })
            {
                exact_fields = None;
                is_accessor = true;
                self.advance()?;
            }

            if self.is_punctuator(Punctuator::LeftBracket) {
                // Index signature `[k: string]: T` or mapped type `[K in keyof T]: U`
                let bracket_start = self.current().span.start.byte_offset;
                exact_fields = None;
                self.skip_ts_balanced_brackets()?;
                let bracket_end = self
                    .previous_end
                    .unwrap_or(self.current().span.start.byte_offset);
                let _ = self.consume_punctuator(Punctuator::Plus)?;
                let _ = self.consume_punctuator(Punctuator::Minus)?;
                let _ = self.consume_punctuator(Punctuator::Question)?;
                #[cfg(feature = "ui")]
                let mut val_ui = None;
                if self.consume_punctuator(Punctuator::Colon)? {
                    let _ = self.parse_ts_type()?;
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        val_ui = self.ui_meta.last_parsed_type.take();
                    }
                }
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let sp = crate::engine::compiler::lexer::Span::new(
                        member_start,
                        self.current().span.start,
                    );
                    let head_src = &self.lexer.source()[bracket_start..bracket_end];
                    if head_src.contains(" in ") {
                        ui_members.push(
                            crate::engine::compiler::ui::front_end::UiObjectMember::MappedType {
                                span: sp,
                            },
                        );
                    } else {
                        ui_members.push(
                            crate::engine::compiler::ui::front_end::UiObjectMember::IndexSignature {
                                val_ty: val_ui.unwrap_or(
                                    crate::engine::compiler::ui::front_end::UiTypeExpr::Unknown(sp),
                                ),
                                span: sp,
                            },
                        );
                    }
                }
                #[cfg(not(feature = "ui"))]
                let _ = (bracket_start, bracket_end);
                let _ = self.consume_punctuator(Punctuator::Semicolon)?;
                let _ = self.consume_punctuator(Punctuator::Comma)?;
                continue;
            }

            // Member name
            let field_name: Option<Box<str>> = match self.current().kind {
                TokenKind::Identifier(id) => {
                    let text = self.identifier_text(&id).into_owned();
                    self.advance()?;
                    Some(text.into_boxed_str())
                }
                TokenKind::Keyword(kw) => {
                    let text = kw.as_str().to_owned();
                    self.advance()?;
                    Some(text.into_boxed_str())
                }
                TokenKind::String(_) => {
                    let s = self.decode_string_literal(self.current().span)?;
                    self.advance()?;
                    Some(s.to_utf8_lossy().into_boxed_str())
                }
                TokenKind::Number(_) => {
                    exact_fields = None;
                    self.advance()?;
                    None
                }
                _ => return Err(self.syntax_here("property name expected in TypeScript type")),
            };

            let optional = self.consume_punctuator(Punctuator::Question)?;
            if optional {
                exact_fields = None;
            }

            if self.is_punctuator(Punctuator::Less) || self.is_punctuator(Punctuator::LeftParen) {
                // Method signature `m<T>(x: T): R`
                exact_fields = None;
                if self.is_punctuator(Punctuator::Less) {
                    self.parse_ts_type_parameters()?;
                }
                self.expect_punctuator(Punctuator::LeftParen)?;
                if !self.consume_punctuator(Punctuator::RightParen)? {
                    let _ = self.parse_ts_paren_or_fn_params()?;
                }
                if self.consume_punctuator(Punctuator::Colon)? {
                    let _ = self.parse_ts_type()?;
                }
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let sp = crate::engine::compiler::lexer::Span::new(
                        member_start,
                        self.current().span.start,
                    );
                    ui_members.push(
                        crate::engine::compiler::ui::front_end::UiObjectMember::NonPlain {
                            desc: "method signature".to_owned(),
                            span: sp,
                        },
                    );
                }
            } else {
                let field_hint = if self.consume_punctuator(Punctuator::Colon)? {
                    self.parse_ts_type()?
                } else {
                    #[cfg(feature = "ui")]
                    if self.ui_mode {
                        self.ui_meta.last_parsed_type = None;
                    }
                    TsTypeHint::Unknown
                };
                #[cfg(feature = "ui")]
                if self.ui_mode {
                    let sp = crate::engine::compiler::lexer::Span::new(
                        member_start,
                        self.current().span.start,
                    );
                    let fty = self
                        .ui_meta
                        .last_parsed_type
                        .take()
                        .unwrap_or(crate::engine::compiler::ui::front_end::UiTypeExpr::Any(sp));
                    if is_accessor || field_name.is_none() {
                        ui_members.push(
                            crate::engine::compiler::ui::front_end::UiObjectMember::NonPlain {
                                desc: "accessor or numeric property".to_owned(),
                                span: sp,
                            },
                        );
                    } else if let Some(ref fname) = field_name {
                        ui_members.push(
                            crate::engine::compiler::ui::front_end::UiObjectMember::Property {
                                name: (**fname).to_owned(),
                                ty: fty,
                                optional,
                                readonly: is_readonly,
                                span: sp,
                            },
                        );
                    }
                }
                #[cfg(not(feature = "ui"))]
                let _ = (member_start, is_readonly, is_accessor);
                if !optional && field_name.is_some() {
                    plain_field_count += 1;
                } else {
                    had_non_plain = true;
                }
                if let (Some(fields), Some(name)) = (&mut exact_fields, field_name) {
                    if fields.iter().any(|(k, _)| *k == name) {
                        had_non_plain = true;
                        exact_fields = None;
                    } else if fields.len() >= oxide_core::bytecode::MAX_PACKED_FIELDS {
                        exact_fields = None;
                    } else {
                        fields.push((name, field_hint.as_field_type()));
                    }
                }
            }
            let _ = self.consume_punctuator(Punctuator::Semicolon)?;
            let _ = self.consume_punctuator(Punctuator::Comma)?;
        }
        self.expect_punctuator(Punctuator::RightBrace)?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            self.ui_meta.last_object_members = ui_members;
        }
        if !had_non_plain && plain_field_count > oxide_core::bytecode::MAX_PACKED_FIELDS {
            self.ts_env.last_overflow_field_count = plain_field_count;
        }
        Ok(exact_fields
            .filter(|f| !f.is_empty() && f.len() <= oxide_core::bytecode::MAX_PACKED_FIELDS))
    }

    /// Consumes an optional `: Type` annotation if in TypeScript mode.
    pub(in crate::engine::compiler) fn maybe_parse_ts_type_annotation(
        &mut self,
    ) -> Result<TsTypeHint, Error> {
        #[cfg(feature = "ui")]
        if self.ui_mode {
            self.ui_meta.last_parsed_type = None;
        }
        if self.typescript && self.consume_punctuator(Punctuator::Colon)? {
            self.parse_ts_type()
        } else {
            Ok(TsTypeHint::Unknown)
        }
    }

    /// Non-committing probe: if `< ... >` at `self.current()` is immediately followed
    /// by `(` or a template literal (i.e. a TypeScript generic call `foo<number>(x)`
    /// or `new Box<State>(s)`), consumes `< ... >` and returns `true`; otherwise
    /// leaves parser state completely untouched and returns `false`!
    pub(in crate::engine::compiler) fn try_consume_ts_call_type_arguments(
        &mut self,
    ) -> Result<bool, Error> {
        if !self.typescript || !self.is_punctuator(Punctuator::Less) {
            return Ok(false);
        }
        let start_pos = self.current().span.start;
        let mut lexer = self.lexer.clone();
        lexer.seek(start_pos);
        if !self.probe_ts_angle_brackets_before_call(&mut lexer) {
            return Ok(false);
        }
        self.parse_ts_type_arguments()?;
        #[cfg(feature = "ui")]
        if self.ui_mode {
            let args = core::mem::take(&mut self.ui_meta.last_type_args);
            let sp =
                crate::engine::compiler::lexer::Span::new(start_pos, self.current().span.start);
            let call_arg_id = self.ui_meta.call_type_args.len() as u32;
            self.ui_meta.call_type_args.push((args, sp));
            let mark_id = self.ui_meta.push_mark(
                crate::engine::compiler::ui::front_end::UiMarkKind::CallTypeArgs(call_arg_id),
            );
            self.emit(IrOp::UiMark(mark_id))?;
        }
        Ok(true)
    }

    pub(in crate::engine::compiler) fn probe_ts_angle_brackets_before_call(
        &self,
        lexer: &mut Lexer<'source>,
    ) -> bool {
        self.probe_ts_angle_brackets_next_token(lexer).is_some()
    }

    pub(in crate::engine::compiler) fn probe_ts_angle_brackets_next_token(
        &self,
        lexer: &mut Lexer<'source>,
    ) -> Option<crate::engine::compiler::lexer::Token<'source>> {
        let first = self.probe_token(lexer, LexicalGoal::Div).ok()?;
        if !matches!(first.kind, TokenKind::Punctuator(Punctuator::Less)) {
            return None;
        }
        let mut angle_depth = 1i32;
        let mut paren_depth = 0i32;
        let mut steps = 0usize;
        while angle_depth > 0 {
            steps += 1;
            if steps > 256 {
                return None;
            }
            let tok = self.probe_token(lexer, LexicalGoal::Div).ok()?;
            match tok.kind {
                TokenKind::Punctuator(Punctuator::Less) if paren_depth == 0 => angle_depth += 1,
                TokenKind::Punctuator(Punctuator::Greater) if paren_depth == 0 => {
                    angle_depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::ShiftRight) if paren_depth == 0 => {
                    if angle_depth >= 2 {
                        angle_depth -= 2;
                    } else {
                        return None;
                    }
                }
                TokenKind::Punctuator(Punctuator::UnsignedShiftRight) if paren_depth == 0 => {
                    if angle_depth >= 3 {
                        angle_depth -= 3;
                    } else {
                        return None;
                    }
                }
                TokenKind::Punctuator(
                    Punctuator::LeftParen | Punctuator::LeftBracket | Punctuator::LeftBrace,
                ) => paren_depth += 1,
                TokenKind::Punctuator(
                    Punctuator::RightParen | Punctuator::RightBracket | Punctuator::RightBrace,
                ) => {
                    if paren_depth == 0 {
                        return None;
                    }
                    paren_depth -= 1;
                }
                // Tokens that cannot appear at top-level of `<TypeArgs>` (e.g. `a < b && c > (d)`):
                TokenKind::Punctuator(
                    Punctuator::LogicalAnd
                    | Punctuator::LogicalOr
                    | Punctuator::Semicolon
                    | Punctuator::Plus
                    | Punctuator::Minus
                    | Punctuator::EqualEqual
                    | Punctuator::StrictEqual
                    | Punctuator::NotEqual
                    | Punctuator::StrictNotEqual,
                ) if paren_depth == 0 => return None,
                TokenKind::Eof => return None,
                _ => {}
            }
        }
        let after = self.probe_token(lexer, LexicalGoal::Div).ok()?;
        matches!(
            after.kind,
            TokenKind::Punctuator(Punctuator::LeftParen) | TokenKind::Template(_)
        )
        .then_some(after)
    }

    /// Used by `scan_parenthesized_arrow` when `):` is encountered in TypeScript mode:
    /// skips the return type annotation on `lexer` and returns whether `=>` follows
    /// on the same line!
    pub(in crate::engine::compiler) fn probe_ts_return_type_then_arrow(
        &self,
        lexer: &mut Lexer<'source>,
    ) -> bool {
        let mut delimiters: Vec<ForHeadDelimiter> = Vec::new();
        let mut angle_depth = 0i32;
        let mut saw_type_token = false;
        let mut steps = 0usize;
        loop {
            steps += 1;
            if steps > 256 {
                return false;
            }
            let Ok(tok) = self.probe_token(lexer, LexicalGoal::Div) else {
                return false;
            };
            if delimiters.is_empty() && angle_depth == 0 {
                if matches!(tok.kind, TokenKind::Punctuator(Punctuator::Arrow)) {
                    return saw_type_token && !tok.line_terminator_before;
                }
                // Note: in `cond ? (a): b => c : d`, `b => c` has `=>` after `b`, wait:
                // `(a)` had no `:` inside `(a)`, whereas `(a: number): number => ...` has
                // valid TS type tokens followed by `=>`! Disallow `;` or `=` at depth 0.
                if matches!(
                    tok.kind,
                    TokenKind::Punctuator(
                        Punctuator::Semicolon | Punctuator::Equal | Punctuator::Comma
                    ) | TokenKind::Eof
                ) {
                    return false;
                }
            }
            saw_type_token = true;
            match tok.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => {
                    delimiters.push(ForHeadDelimiter::Parenthesis);
                }
                TokenKind::Punctuator(Punctuator::LeftBracket) => {
                    delimiters.push(ForHeadDelimiter::Bracket);
                }
                TokenKind::Punctuator(Punctuator::LeftBrace) => {
                    delimiters.push(ForHeadDelimiter::Brace);
                }
                TokenKind::Punctuator(Punctuator::RightParen) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Parenthesis) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBracket) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Bracket) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Brace) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::Less) if delimiters.is_empty() => {
                    angle_depth += 1;
                }
                TokenKind::Punctuator(Punctuator::Greater)
                    if delimiters.is_empty() && angle_depth > 0 =>
                {
                    angle_depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::ShiftRight)
                    if delimiters.is_empty() && angle_depth >= 2 =>
                {
                    angle_depth -= 2;
                }
                TokenKind::Eof => return false,
                _ => {}
            }
        }
    }

    /// Probes from `?` or `:` after a parameter destructuring pattern and returns
    /// whether `=` follows the optional type annotation at depth 0.
    pub(in crate::engine::compiler) fn probe_ts_type_followed_by_equal(
        &self,
        lexer: &mut Lexer<'source>,
    ) -> bool {
        let Ok(first) = self.probe_token(lexer, LexicalGoal::Div) else {
            return false;
        };
        let next = if matches!(first.kind, TokenKind::Punctuator(Punctuator::Question)) {
            let Ok(tok) = self.probe_token(lexer, LexicalGoal::Div) else {
                return false;
            };
            tok
        } else {
            first
        };
        if matches!(next.kind, TokenKind::Punctuator(Punctuator::Equal)) {
            return true;
        }
        if !matches!(next.kind, TokenKind::Punctuator(Punctuator::Colon)) {
            return false;
        }
        let mut delimiters: Vec<ForHeadDelimiter> = Vec::new();
        let mut angle_depth = 0i32;
        let mut steps = 0usize;
        loop {
            steps += 1;
            if steps > 256 {
                return false;
            }
            let Ok(tok) = self.probe_token(lexer, LexicalGoal::Div) else {
                return false;
            };
            if delimiters.is_empty() && angle_depth == 0 {
                if matches!(tok.kind, TokenKind::Punctuator(Punctuator::Equal)) {
                    return true;
                }
                if matches!(
                    tok.kind,
                    TokenKind::Punctuator(
                        Punctuator::Comma | Punctuator::RightParen | Punctuator::Semicolon
                    ) | TokenKind::Eof
                ) {
                    return false;
                }
            }
            match tok.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => {
                    delimiters.push(ForHeadDelimiter::Parenthesis);
                }
                TokenKind::Punctuator(Punctuator::LeftBracket) => {
                    delimiters.push(ForHeadDelimiter::Bracket);
                }
                TokenKind::Punctuator(Punctuator::LeftBrace) => {
                    delimiters.push(ForHeadDelimiter::Brace);
                }
                TokenKind::Punctuator(Punctuator::RightParen) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Parenthesis) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBracket) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Bracket) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Brace) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::Less) if delimiters.is_empty() => {
                    angle_depth += 1;
                }
                TokenKind::Punctuator(Punctuator::Greater)
                    if delimiters.is_empty() && angle_depth > 0 =>
                {
                    angle_depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::ShiftRight)
                    if delimiters.is_empty() && angle_depth >= 2 =>
                {
                    angle_depth -= 2;
                }
                TokenKind::Eof => return false,
                _ => {}
            }
        }
    }

    /// Non-committing probe for a generic arrow function `<T, U = any>(x: T) => ...`
    /// in expression position.
    pub(in crate::engine::compiler) fn ts_generic_arrow_ahead(&self) -> bool {
        if !self.typescript || !self.is_punctuator(Punctuator::Less) {
            return false;
        }
        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.start);
        let Some(paren_tok) = self.probe_ts_angle_brackets_next_token(&mut lexer) else {
            return false;
        };
        if !matches!(paren_tok.kind, TokenKind::Punctuator(Punctuator::LeftParen)) {
            return false;
        }
        self.parenthesized_arrow_ahead(paren_tok.span)
    }

    /// Non-committing probe: true when `self.current()` begins a bodyless TypeScript
    /// function overload signature `[async] function [*] [Name] [<T>] ( ... ) [: R] ;`.
    pub(in crate::engine::compiler) fn ts_function_overload_ahead(&self) -> bool {
        if !self.typescript {
            return false;
        }
        let is_fn = matches!(self.current().kind, TokenKind::Keyword(Keyword::Function));
        let is_async_fn = !is_fn && self.async_function_ahead();
        if !is_fn && !is_async_fn {
            return false;
        }
        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.start);
        if is_async_fn && self.probe_token(&mut lexer, LexicalGoal::Div).is_err() {
            return false;
        }
        let Ok(fn_tok) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return false;
        };
        if !matches!(fn_tok.kind, TokenKind::Keyword(Keyword::Function)) {
            return false;
        }
        let Ok(mut tok) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
            return false;
        };
        if matches!(tok.kind, TokenKind::Punctuator(Punctuator::Multiply)) {
            let Ok(next) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
                return false;
            };
            tok = next;
        }
        if matches!(tok.kind, TokenKind::Identifier(_) | TokenKind::Keyword(_)) {
            let Ok(next) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
                return false;
            };
            tok = next;
        }
        if matches!(tok.kind, TokenKind::Punctuator(Punctuator::Less)) {
            let mut angle = 1i32;
            let mut steps = 0usize;
            while angle > 0 {
                steps += 1;
                if steps > 512 {
                    return false;
                }
                let Ok(t) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
                    return false;
                };
                match t.kind {
                    TokenKind::Punctuator(Punctuator::Less) => angle += 1,
                    TokenKind::Punctuator(Punctuator::Greater) => angle -= 1,
                    TokenKind::Punctuator(Punctuator::ShiftRight) if angle >= 2 => angle -= 2,
                    TokenKind::Punctuator(Punctuator::UnsignedShiftRight) if angle >= 3 => {
                        angle -= 3;
                    }
                    TokenKind::Eof => return false,
                    _ => {}
                }
            }
            let Ok(next) = self.probe_token(&mut lexer, LexicalGoal::Div) else {
                return false;
            };
            tok = next;
        }
        if !matches!(tok.kind, TokenKind::Punctuator(Punctuator::LeftParen)) {
            return false;
        }
        self.probe_ts_overload_after_lparen(&mut lexer)
    }

    /// Non-committing probe: true when `self.current()` is `(` of a bodyless TypeScript
    /// class method or constructor overload signature `( ... ) [: R] ;`.
    pub(in crate::engine::compiler) fn ts_method_overload_ahead(&self) -> bool {
        if !self.typescript || !self.is_punctuator(Punctuator::LeftParen) {
            return false;
        }
        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.end);
        self.probe_ts_overload_after_lparen(&mut lexer)
    }

    /// Given `lexer` positioned immediately after the opening `(` of a formal parameter
    /// list, returns `true` iff the signature has no `{ ... }` body.
    fn probe_ts_overload_after_lparen(&self, lexer: &mut Lexer<'source>) -> bool {
        let mut delimiters = vec![ForHeadDelimiter::Parenthesis];
        let mut steps = 0usize;
        while !delimiters.is_empty() {
            steps += 1;
            if steps > 2048 {
                return false;
            }
            let Ok(tok) = self.probe_token(lexer, LexicalGoal::Div) else {
                return false;
            };
            match tok.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => {
                    delimiters.push(ForHeadDelimiter::Parenthesis);
                }
                TokenKind::Punctuator(Punctuator::LeftBracket) => {
                    delimiters.push(ForHeadDelimiter::Bracket);
                }
                TokenKind::Punctuator(Punctuator::LeftBrace) => {
                    delimiters.push(ForHeadDelimiter::Brace);
                }
                TokenKind::Punctuator(Punctuator::RightParen) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Parenthesis) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBracket) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Bracket) {
                        return false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Brace) {
                        return false;
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
        }

        let Ok(after_paren) = self.probe_token(lexer, LexicalGoal::Div) else {
            return false;
        };
        match after_paren.kind {
            TokenKind::Punctuator(Punctuator::LeftBrace) => return false,
            TokenKind::Punctuator(Punctuator::Semicolon | Punctuator::RightBrace)
            | TokenKind::Eof => return true,
            TokenKind::Punctuator(Punctuator::Colon) => {}
            _ => return after_paren.line_terminator_before,
        }

        let mut angle_depth = 0i32;
        let mut expecting_type_operand = true;
        loop {
            steps += 1;
            if steps > 2048 {
                return false;
            }
            let Ok(tok) = self.probe_token(lexer, LexicalGoal::Div) else {
                return false;
            };
            if delimiters.is_empty() && angle_depth == 0 {
                match &tok.kind {
                    TokenKind::Punctuator(Punctuator::Semicolon | Punctuator::RightBrace)
                    | TokenKind::Eof => return true,
                    TokenKind::Punctuator(Punctuator::LeftBrace) => {
                        if !expecting_type_operand {
                            return false;
                        }
                        delimiters.push(ForHeadDelimiter::Brace);
                        continue;
                    }
                    _ if !expecting_type_operand
                        && tok.line_terminator_before
                        && !matches!(
                            tok.kind,
                            TokenKind::Punctuator(
                                Punctuator::BitOr
                                    | Punctuator::BitAnd
                                    | Punctuator::Question
                                    | Punctuator::Colon
                            )
                        ) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            match &tok.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => {
                    delimiters.push(ForHeadDelimiter::Parenthesis);
                }
                TokenKind::Punctuator(Punctuator::LeftBracket) => {
                    delimiters.push(ForHeadDelimiter::Bracket);
                }
                TokenKind::Punctuator(Punctuator::LeftBrace) => {
                    delimiters.push(ForHeadDelimiter::Brace);
                }
                TokenKind::Punctuator(Punctuator::RightParen) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Parenthesis) {
                        return false;
                    }
                    if delimiters.is_empty() && angle_depth == 0 {
                        expecting_type_operand = false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBracket) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Bracket) {
                        return false;
                    }
                    if delimiters.is_empty() && angle_depth == 0 {
                        expecting_type_operand = false;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Brace) {
                        return false;
                    }
                    if delimiters.is_empty() && angle_depth == 0 {
                        expecting_type_operand = false;
                    }
                }
                TokenKind::Punctuator(Punctuator::Less) if delimiters.is_empty() => {
                    angle_depth += 1;
                }
                TokenKind::Punctuator(Punctuator::Greater)
                    if delimiters.is_empty() && angle_depth > 0 =>
                {
                    angle_depth -= 1;
                    if angle_depth == 0 {
                        expecting_type_operand = false;
                    }
                }
                TokenKind::Punctuator(Punctuator::ShiftRight)
                    if delimiters.is_empty() && angle_depth >= 2 =>
                {
                    angle_depth -= 2;
                    if angle_depth == 0 {
                        expecting_type_operand = false;
                    }
                }
                TokenKind::Punctuator(Punctuator::UnsignedShiftRight)
                    if delimiters.is_empty() && angle_depth >= 3 =>
                {
                    angle_depth -= 3;
                    if angle_depth == 0 {
                        expecting_type_operand = false;
                    }
                }
                TokenKind::Eof => return true,
                _ if delimiters.is_empty() && angle_depth == 0 => {
                    expecting_type_operand = match &tok.kind {
                        TokenKind::Punctuator(
                            Punctuator::BitOr
                            | Punctuator::BitAnd
                            | Punctuator::Question
                            | Punctuator::Colon
                            | Punctuator::Arrow,
                        ) => true,
                        TokenKind::Keyword(Keyword::Extends | Keyword::New) => true,
                        TokenKind::Identifier(id) if !id.has_escape => matches!(
                            id.raw,
                            "keyof" | "readonly" | "unique" | "infer" | "is" | "asserts"
                        ),
                        _ => false,
                    };
                }
                _ => {}
            }
        }
    }

    /// Consumes a bodyless TypeScript function overload signature `[async] function ... ;`.
    pub(in crate::engine::compiler) fn skip_ts_function_overload(&mut self) -> Result<(), Error> {
        if self.is_ts_contextual("async") {
            self.advance()?;
        }
        if !matches!(self.current().kind, TokenKind::Keyword(Keyword::Function)) {
            return Err(self.syntax_here("expecting 'function'"));
        }
        self.advance()?;
        let _ = self.consume_punctuator(Punctuator::Multiply)?;
        if matches!(
            self.current().kind,
            TokenKind::Identifier(_) | TokenKind::Keyword(_)
        ) {
            self.advance()?;
        }
        if self.is_punctuator(Punctuator::Less) {
            self.parse_ts_type_parameters()?;
        }
        self.skip_ts_overload_from_lparen()
    }

    /// Consumes `( ... ) [: ReturnType] ;` of a bodyless TypeScript overload signature.
    pub(in crate::engine::compiler) fn skip_ts_overload_from_lparen(
        &mut self,
    ) -> Result<(), Error> {
        self.skip_ts_balanced_brackets()?;
        let _ = self.maybe_parse_ts_type_annotation()?;
        self.consume_statement_terminator()
    }
}

#[cfg(not(feature = "typescript"))]
impl<'source> Parser<'source> {
    #[inline(always)]
    pub(in crate::engine::compiler) fn is_ts_contextual(&self, _word: &str) -> bool {
        false
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn peek_next_div_token(
        &self,
    ) -> Option<crate::engine::compiler::lexer::Token<'source>> {
        None
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn try_parse_ts_statement(
        &mut self,
        _position: StatementPosition,
    ) -> Result<bool, Error> {
        Ok(false)
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn parse_ts_interface_declaration(
        &mut self,
    ) -> Result<(), Error> {
        Ok(())
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn parse_ts_type_alias_declaration(
        &mut self,
    ) -> Result<(), Error> {
        Ok(())
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn parse_ts_enum_declaration(
        &mut self,
        _is_const: bool,
    ) -> Result<(), Error> {
        Ok(())
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn parse_ts_type_parameters(&mut self) -> Result<(), Error> {
        Ok(())
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn parse_ts_type_arguments(&mut self) -> Result<(), Error> {
        Ok(())
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn parse_ts_type(&mut self) -> Result<TsTypeHint, Error> {
        Ok(TsTypeHint::Unknown)
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn maybe_parse_ts_type_annotation(
        &mut self,
    ) -> Result<TsTypeHint, Error> {
        Ok(TsTypeHint::Unknown)
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn try_consume_ts_call_type_arguments(
        &mut self,
    ) -> Result<bool, Error> {
        Ok(false)
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn probe_ts_angle_brackets_next_token(
        &self,
        _lexer: &mut Lexer<'source>,
    ) -> Option<crate::engine::compiler::lexer::Token<'source>> {
        None
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn probe_ts_return_type_then_arrow(
        &self,
        _lexer: &mut Lexer<'source>,
    ) -> bool {
        false
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn probe_ts_type_followed_by_equal(
        &self,
        _lexer: &mut Lexer<'source>,
    ) -> bool {
        false
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn ts_generic_arrow_ahead(&self) -> bool {
        false
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn ts_function_overload_ahead(&self) -> bool {
        false
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn ts_method_overload_ahead(&self) -> bool {
        false
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn skip_ts_function_overload(&mut self) -> Result<(), Error> {
        Ok(())
    }

    #[inline(always)]
    pub(in crate::engine::compiler) fn skip_ts_overload_from_lparen(
        &mut self,
    ) -> Result<(), Error> {
        Ok(())
    }
}
