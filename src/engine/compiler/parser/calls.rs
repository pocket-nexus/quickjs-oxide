//! Call, constructor, super and import expression grammar emitting Register HIR.

use crate::engine::api::error::Error;
use crate::engine::compiler::MAX_CALL_ARGUMENTS;
use crate::engine::compiler::hir::{
    EvalKind, FunctionKind, HirConstant, HirOp, IdentAccess, UnaryOp, VReg, VRegRange,
};
use crate::engine::compiler::lexer::{Punctuator, Span, TokenKind};
use crate::engine::compiler::parser::context::{MemberReference, Parser, PendingMemberRef};
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::compiler::pseudo_binding::{
    ACTIVE_FUNCTION_LOCAL_NAME, HOME_OBJECT_LOCAL_NAME, NEW_TARGET_LOCAL_NAME, THIS_LOCAL_NAME,
};
use crate::engine::compiler::stack_guard::ParserStackFrame;
use crate::engine::value::PrimitiveValue as Value;

pub(in crate::engine::compiler) enum ParsedCallArgs {
    /// Fixed argument slice `start..` stored in `LookaheadCache::call_args_scratch`
    /// (already prefixed with `callee`/`new_target` when requested).
    Fixed {
        start: usize,
        arg_count: usize,
    },
    Spread(VReg),
}

impl<'source> Parser<'source> {
    /// Parse the contents of an already-consumed `(`, optionally prepending a
    /// fixed-call prefix (`callee` for method/`new` calls, `new_target` for
    /// `super()`). Callers MUST drain a `ParsedCallArgs::Fixed` result via
    /// [`Self::finish_fixed_call_args`].
    pub(in crate::engine::compiler) fn parse_call_arguments_with_prefix(
        &mut self,
        prefix: Option<VReg>,
    ) -> Result<ParsedCallArgs, Error> {
        self.parse_recursion(ParserStackFrame::CallArguments, |parser| {
            parser.parse_call_arguments_inner(prefix)
        })
    }

    /// Push a `ParsedCallArgs::Fixed` slice into the current function's HIR
    /// argument pool and release its scratch frame.
    #[inline]
    pub(in crate::engine::compiler) fn finish_fixed_call_args(
        &mut self,
        start: usize,
    ) -> VRegRange {
        let is_summary = self.is_summary();
        let scratch = &mut self.lookahead.get_mut().call_args_scratch;
        let range = if is_summary {
            VRegRange::EMPTY
        } else {
            let args = &scratch[start..];
            let f = &mut self.functions[self.current_function];
            f.hir.push_args(args)
        };
        scratch.truncate(start);
        range
    }

    fn parse_call_arguments_inner(
        &mut self,
        prefix: Option<VReg>,
    ) -> Result<ParsedCallArgs, Error> {
        let start = self.lookahead.get_mut().call_args_scratch.len();
        if let Some(p) = prefix {
            self.lookahead.get_mut().call_args_scratch.push(p);
        }
        let args_start = self.lookahead.get_mut().call_args_scratch.len();
        let mut arg_count = 0usize;
        let res: Result<ParsedCallArgs, Error> = (|| {
            while !self.is_punctuator(Punctuator::RightParen) {
                if arg_count >= MAX_CALL_ARGUMENTS {
                    return Err(self.syntax_here("Too many call arguments"));
                }
                if self.is_punctuator(Punctuator::Ellipsis) {
                    break;
                }
                self.parse_assignment_allow_in()?;
                let v = self.pop_val()?;
                self.add_compat_depth(1);
                self.lookahead.get_mut().call_args_scratch.push(v);
                arg_count += 1;
                if self.is_punctuator(Punctuator::RightParen) {
                    break;
                }
                self.expect_punctuator(Punctuator::Comma)?;
            }

            if !self.is_punctuator(Punctuator::Ellipsis) {
                self.expect_punctuator(Punctuator::RightParen)?;
                self.sub_compat_depth(arg_count);
                return Ok(ParsedCallArgs::Fixed { start, arg_count });
            }

            // Convert fixed prefix into a dense array and append remaining elements/spreads.
            let prefix_len = arg_count;
            self.sub_compat_depth(prefix_len);
            self.add_compat_depth(2);
            let range = {
                let is_summary = self.is_summary();
                let scratch = &mut self.lookahead.get_mut().call_args_scratch;
                let range = if is_summary {
                    VRegRange::EMPTY
                } else {
                    let f = &mut self.functions[self.current_function];
                    f.hir.push_args(&scratch[args_start..])
                };
                scratch.truncate(start);
                range
            };
            let (_, arr) = self.emit_val_op_at(HirOp::NewArray(range), None);
            let (_, mut cur_idx) = self.emit_val_op_at(
                HirOp::ConstInt(
                    i32::try_from(prefix_len)
                        .map_err(|_| Error::internal("spread argument index does not fit i32"))?,
                ),
                None,
            );

            while !self.is_punctuator(Punctuator::RightParen) {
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
                    let (_, next_idx) = self.emit_val_op_at(
                        HirOp::Unary {
                            op: UnaryOp::Inc,
                            src: cur_idx,
                        },
                        None,
                    );
                    cur_idx = next_idx;
                }
                if self.is_punctuator(Punctuator::RightParen) {
                    break;
                }
                self.expect_punctuator(Punctuator::Comma)?;
            }
            self.expect_punctuator(Punctuator::RightParen)?;
            self.sub_compat_depth(2);
            Ok(ParsedCallArgs::Spread(arr))
        })();
        if res.is_err() {
            self.lookahead.get_mut().call_args_scratch.truncate(start);
        }
        res
    }

    pub(in crate::engine::compiler) fn parse_new_expression(&mut self) -> Result<(), Error> {
        let new_span = self.current().span;
        self.advance()?;
        if self.consume_punctuator(Punctuator::Dot)? {
            let token = *self.current();
            let TokenKind::Identifier(identifier) = token.kind else {
                return Err(self.syntax_here("expecting target"));
            };
            if !self.is_unescaped_name(&identifier, "target") {
                return Err(self.syntax_here("expecting target"));
            }
            if matches!(self.current_ir().kind, FunctionKind::Eval(EvalKind::None)) {
                return Err(Error::internal("eval root has no eval kind"));
            }
            if !self.current_new_target_allowed() {
                return Err(Error::syntax(
                    "new.target only allowed within functions",
                    new_span,
                ));
            }
            self.advance()?;
            if matches!(self.current_ir().kind, FunctionKind::Arrow) {
                let name = self.pseudo_name(NEW_TARGET_LOCAL_NAME);
                let scope = self.current_ir().context.current_scope;
                let (_, dst) = self.emit_unresolved_ident(
                    name,
                    new_span,
                    scope,
                    IdentAccess::Get,
                    VReg::NONE,
                    VReg::NONE,
                    None,
                )?;
                self.push_val(dst);
            } else {
                self.emit_push_at(HirOp::NewTarget, None);
            }
            self.anonymous_function_definition = None;
            return Ok(());
        }

        let weight = self.enter_recursion(ParserStackFrame::NewWithoutArguments)?;
        let result = self.parse_new_constructor_tail();
        if result.is_ok() {
            self.leave_recursion(weight);
        }
        result
    }

    fn parse_new_constructor_tail(&mut self) -> Result<(), Error> {
        self.parse_primary(false)?;
        loop {
            if self.is_punctuator(Punctuator::OptionalChain) {
                return Err(self.syntax_here("new keyword cannot be used with an optional chain"));
            }
            if self.parse_member_suffix()? {
                continue;
            }
            if self.parse_tagged_template_suffix()? {
                continue;
            }
            break;
        }
        let callee = self.pop_val()?;
        self.add_compat_depth(2);
        let no_arguments_span = self.current().span;
        let (arguments, construct_span) = if self.is_punctuator(Punctuator::LeftParen) {
            let call_span = self.current().span;
            self.advance()?;
            (
                self.parse_recursion(ParserStackFrame::ConstructArguments, |parser| {
                    parser.parse_call_arguments_inner(Some(callee))
                })?,
                call_span,
            )
        } else {
            let start = self.lookahead.get_mut().call_args_scratch.len();
            self.lookahead.get_mut().call_args_scratch.push(callee);
            (
                ParsedCallArgs::Fixed {
                    start,
                    arg_count: 0,
                },
                no_arguments_span,
            )
        };
        let site = Some(source_offset(construct_span)?);
        match arguments {
            ParsedCallArgs::Fixed { start, arg_count } => {
                // QuickJS compat depth: callee + new_target + args
                self.record_compat_extra(arg_count);
                self.sub_compat_depth(2);
                let range = self.finish_fixed_call_args(start);
                self.emit_push_at(
                    HirOp::Construct {
                        callee,
                        args: range,
                    },
                    site,
                );
            }
            ParsedCallArgs::Spread(args_arr) => {
                self.record_compat_extra(1);
                self.sub_compat_depth(2);
                self.emit_push_at(
                    HirOp::ConstructSpread {
                        callee,
                        new_target: callee,
                        args_arr,
                    },
                    site,
                );
            }
        }
        self.anonymous_function_definition = None;
        self.clear_tail_refs();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_super_property(
        &mut self,
        super_span: Span,
    ) -> Result<(), Error> {
        self.advance()?;
        if self.is_punctuator(Punctuator::LeftParen) {
            if !self.current_ir().super_call_allowed {
                return Err(
                    self.syntax_here("super() is only valid in a derived class constructor")
                );
            }
            let call_span = self.current().span;
            let scope = self.current_ir().context.current_scope;
            let active_name = self.pseudo_name(ACTIVE_FUNCTION_LOCAL_NAME);
            let (_, active_fn) = self.emit_unresolved_ident(
                active_name,
                super_span,
                scope,
                IdentAccess::Get,
                VReg::NONE,
                VReg::NONE,
                None,
            )?;
            let (_, super_ctor) = self.emit_val_op_at(HirOp::GetSuper(active_fn), None);
            let nt_name = self.pseudo_name(NEW_TARGET_LOCAL_NAME);
            let (_, new_target) = self.emit_unresolved_ident(
                nt_name,
                super_span,
                scope,
                IdentAccess::Get,
                VReg::NONE,
                VReg::NONE,
                None,
            )?;
            self.advance()?;
            self.add_compat_depth(2);
            let arguments = self.parse_call_arguments_with_prefix(Some(new_target))?;
            let call_site = Some(source_offset(call_span)?);
            let (_, constructed) = match arguments {
                ParsedCallArgs::Fixed { start, arg_count } => {
                    self.record_compat_extra(arg_count);
                    self.sub_compat_depth(2);
                    let range = self.finish_fixed_call_args(start);
                    self.emit_val_op_at(
                        HirOp::Construct {
                            callee: super_ctor,
                            args: range,
                        },
                        call_site,
                    )
                }
                ParsedCallArgs::Spread(args_arr) => {
                    self.record_compat_extra(1);
                    self.sub_compat_depth(2);
                    self.emit_val_op_at(
                        HirOp::ConstructSpread {
                            callee: super_ctor,
                            new_target,
                            args_arr,
                        },
                        call_site,
                    )
                }
            };
            let this_name = self.pseudo_name(THIS_LOCAL_NAME);
            self.emit_ident_write(
                this_name,
                super_span,
                scope,
                IdentAccess::InitializeDerivedThis,
                constructed,
                None,
            )?;
            let (_, active_fn2) = self.emit_unresolved_ident(
                active_name,
                super_span,
                scope,
                IdentAccess::Get,
                VReg::NONE,
                VReg::NONE,
                None,
            )?;
            self.emit_void_at(
                HirOp::InitFields {
                    recv: constructed,
                    ctor: active_fn2,
                },
                None,
            );
            self.push_val(constructed);
            self.anonymous_function_definition = None;
            self.clear_tail_refs();
            return Ok(());
        }

        if !matches!(
            self.current().kind,
            TokenKind::Punctuator(Punctuator::Dot | Punctuator::LeftBracket)
        ) {
            return Err(Error::syntax("invalid use of 'super'", self.current().span));
        }
        if !self.current_ir().super_allowed {
            return Err(Error::syntax(
                "'super' is only valid in a method",
                self.current().span,
            ));
        }

        let scope = self.current_ir().context.current_scope;
        let this_name = self.pseudo_name(THIS_LOCAL_NAME);
        let (_, recv) = self.emit_unresolved_ident(
            this_name,
            super_span,
            scope,
            IdentAccess::Get,
            VReg::NONE,
            VReg::NONE,
            None,
        )?;
        let home_name = self.pseudo_name(HOME_OBJECT_LOCAL_NAME);
        let (_, home) = self.emit_unresolved_ident(
            home_name,
            super_span,
            scope,
            IdentAccess::Get,
            VReg::NONE,
            VReg::NONE,
            None,
        )?;
        let (_, base) = self.emit_val_op_at(HirOp::GetSuper(home), None);

        let member_span = self.current().span;
        let key = if self.is_punctuator(Punctuator::Dot) {
            self.advance()?;
            let token = *self.current();
            if self.is_summary() {
                match token.kind {
                    TokenKind::PrivateIdentifier(_) => {
                        return Err(Error::syntax(
                            "private class field forbidden after super",
                            token.span,
                        ));
                    }
                    TokenKind::Identifier(_) | TokenKind::Keyword(_) => {}
                    _ => return Err(self.syntax_here("expecting field name")),
                }
                self.advance()?;
                let key_const = self.reserve_summary_constant()?;
                self.emit_val_op_at(HirOp::Const(key_const), None).1
            } else {
                let name = match token.kind {
                    TokenKind::PrivateIdentifier(_) => {
                        return Err(Error::syntax(
                            "private class field forbidden after super",
                            token.span,
                        ));
                    }
                    TokenKind::Identifier(identifier) => self.intern_identifier(&identifier),
                    TokenKind::Keyword(keyword) => self.intern_name(keyword.as_str()),
                    _ => return Err(self.syntax_here("expecting field name")),
                };
                self.advance()?;
                let value = self.names.js_string(name)?;
                let key_const = self.add_constant(HirConstant::Primitive(Value::String(value)))?;
                self.emit_val_op_at(HirOp::Const(key_const), None).1
            }
        } else {
            self.advance_expression_start()?;
            self.add_compat_depth(2);
            self.parse_expression()?;
            self.expect_punctuator(Punctuator::RightBracket)?;
            let k = self.pop_val()?;
            self.sub_compat_depth(2);
            k
        };
        let site = source_offset(member_span)?;
        let bb = self.current_block();
        let (insn_index, result) =
            self.emit_push_at(HirOp::GetSuperValue { recv, base, key }, Some(site));
        self.set_last_member_ref(PendingMemberRef {
            block: bb,
            insn_index,
            result,
            kind: MemberReference::Super {
                recv,
                base,
                key,
                site,
            },
        });
        self.anonymous_function_definition = None;
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_import_expression(
        &mut self,
        import_span: Span,
        import_call_allowed: bool,
    ) -> Result<(), Error> {
        self.advance()?;
        if self.is_punctuator(Punctuator::Dot) {
            self.advance()?;
            let exact_meta = matches!(
                &self.current().kind,
                TokenKind::Identifier(identifier)
                    if self.is_unescaped_name(identifier, "meta")
            );
            if !exact_meta {
                return Err(self.syntax_here("meta expected"));
            }
            if !self.in_module {
                return Err(self.syntax_here("import.meta only valid in module code"));
            }
            self.advance()?;
            if self.module.is_some() {
                self.ensure_module_import_meta_binding()?;
            }
            let span = if self.is_summary() {
                crate::engine::compiler::hir::op::SpanId(0)
            } else {
                self.current_ir_mut().hir.cold.add_span(import_span)?
            };
            let scope = self.current_ir().context.current_scope;
            self.emit_push_at(
                HirOp::ImportMeta { span, scope },
                Some(source_offset(import_span)?),
            );
            self.anonymous_function_definition = None;
            return Ok(());
        }

        self.expect_punctuator(Punctuator::LeftParen)?;
        if !import_call_allowed {
            return Err(self.syntax_here("invalid use of 'import()'"));
        }

        let weight = self.enter_recursion(ParserStackFrame::DynamicImport)?;
        let result = self.parse_import_arguments(import_span);
        if result.is_ok() {
            self.leave_recursion(weight);
        }
        result
    }

    fn parse_import_arguments(&mut self, import_span: Span) -> Result<(), Error> {
        self.parse_assignment_allow_in()?;
        let spec = self.pop_val()?;
        self.add_compat_depth(1);
        let opts = if self.is_punctuator(Punctuator::Comma) {
            self.advance()?;
            if !self.is_punctuator(Punctuator::RightParen) {
                self.parse_assignment_allow_in()?;
                let v = self.pop_val()?;
                if self.is_punctuator(Punctuator::Comma) {
                    self.advance()?;
                }
                v
            } else {
                self.emit_val_op_at(HirOp::Undefined, None).1
            }
        } else {
            self.emit_val_op_at(HirOp::Undefined, None).1
        };
        self.sub_compat_depth(1);
        self.expect_punctuator(Punctuator::RightParen)?;
        self.emit_push_at(
            HirOp::ImportCall { spec, opts },
            Some(source_offset(import_span)?),
        );
        self.anonymous_function_definition = None;
        Ok(())
    }
}
