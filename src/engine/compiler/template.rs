//! Template literal and tagged-template lowering into Register HIR.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{HirConstant, HirOp, VReg};
use crate::engine::compiler::lexer::{LexicalGoal, Punctuator, TemplatePartKind, TokenKind};
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::compiler::stack_guard::ParserStackFrame;
use crate::engine::value::{JsString, PrimitiveValue as Value};

impl<'source> Parser<'source> {
    pub(super) fn parse_template_literal(&mut self) -> Result<(), Error> {
        let mut call_args: Vec<VReg> = Vec::new();
        let mut started = false;

        loop {
            let token = *self.current();
            let TokenKind::Template(part) = token.kind else {
                return Err(Error::internal(
                    "template parser lost its continuation token",
                ));
            };
            let kind = part.kind;
            let Some(cooked) = self.decode_template_cooked(&part, token.span)? else {
                let initial = matches!(
                    kind,
                    TemplatePartKind::Head | TemplatePartKind::NoSubstitution
                );
                let invalid_span = self
                    .lexer
                    .template_escape_error(token.span.start, initial)
                    .map_err(crate::engine::compiler::parser::diagnostics::lex_error)?
                    .map(|error| error.span);
                return Err(Error::syntax(
                    "malformed escape sequence in string literal",
                    invalid_span.unwrap_or(token.span),
                ));
            };

            if !cooked.is_empty() || !started {
                let c = self.add_constant(HirConstant::AtomString(cooked))?;
                let (_, seg) = self.emit_val_op_at(HirOp::Const(c), None);
                if !started {
                    started = true;
                    if kind == TemplatePartKind::NoSubstitution {
                        self.advance()?;
                        self.push_val(seg);
                        self.anonymous_function_definition = None;
                        return Ok(());
                    }
                    let concat = self.add_constant(HirConstant::Primitive(Value::String(
                        JsString::from_static("concat"),
                    )))?;
                    let (_, method) = self.emit_val_op_at(
                        HirOp::GetField {
                            obj: seg,
                            name: concat,
                        },
                        None,
                    );
                    call_args.push(seg);
                    call_args.push(method);
                    self.add_compat_depth(2);
                } else {
                    call_args.push(seg);
                    self.add_compat_depth(1);
                }
            }

            if kind == TemplatePartKind::Tail {
                // QuickJS compat depth: receiver + method + actual arguments.
                self.sub_compat_depth(call_args.len());
                let range = self.current_ir_mut().hir.push_args(&call_args);
                self.emit_push_at(
                    HirOp::TemplateCall {
                        args: range,
                        method: true,
                    },
                    None,
                );
                self.advance()?;
                self.finish_template_expression();
                return Ok(());
            }
            if !matches!(kind, TemplatePartKind::Head | TemplatePartKind::Middle) {
                return Err(Error::internal("invalid template-part transition"));
            }

            self.advance()?;
            self.parse_recursion(ParserStackFrame::Template, Self::parse_expression)?;
            let sub = self.pop_val()?;
            call_args.push(sub);
            self.add_compat_depth(1);
            self.expect_template_substitution_end()?;
        }
    }

    pub(super) fn parse_tagged_template_suffix(&mut self) -> Result<bool, Error> {
        if !matches!(self.current().kind, TokenKind::Template(_)) {
            return Ok(false);
        }

        let (recv, callee) = if let Some((r, c)) = self.take_tail_method_call_target()? {
            (Some(r), c)
        } else {
            (None, self.pop_val()?)
        };
        self.parse_tagged_template(recv, callee)?;
        Ok(true)
    }

    fn parse_tagged_template(&mut self, recv: Option<VReg>, callee: VReg) -> Result<(), Error> {
        let call_span = self.current().span;
        let constant = self.add_constant(HirConstant::TemplateObject(Box::default()))?;
        let (_, tpl_obj) = self.emit_val_op_at(HirOp::Const(constant), None);
        let mut call_args = Vec::new();
        let method = if let Some(r) = recv {
            call_args.push(r);
            call_args.push(callee);
            true
        } else {
            call_args.push(callee);
            false
        };
        call_args.push(tpl_obj);
        self.add_compat_depth(call_args.len());

        loop {
            let token = *self.current();
            let TokenKind::Template(part) = token.kind else {
                return Err(Error::internal(
                    "tagged template parser lost its continuation token",
                ));
            };
            let kind = part.kind;
            let cooked = self.decode_template_cooked(&part, token.span)?;
            let raw = self.decode_template_raw_value(&part, token.span)?;
            self.append_template_site_part(constant, cooked, raw)?;

            if matches!(
                kind,
                TemplatePartKind::NoSubstitution | TemplatePartKind::Tail
            ) {
                self.sub_compat_depth(call_args.len());
                let range = self.current_ir_mut().hir.push_args(&call_args);
                self.emit_push_at(
                    HirOp::TemplateCall {
                        args: range,
                        method,
                    },
                    Some(source_offset(call_span)?),
                );
                self.advance()?;
                self.finish_template_expression();
                return Ok(());
            }
            if !matches!(kind, TemplatePartKind::Head | TemplatePartKind::Middle) {
                return Err(Error::internal("invalid template-part transition"));
            }

            self.advance()?;
            self.parse_recursion(ParserStackFrame::Template, Self::parse_expression)?;
            let sub = self.pop_val()?;
            if call_args.len() >= u32::MAX as usize {
                return Err(Error::new(ErrorKind::JsInternal, "stack overflow"));
            }
            call_args.push(sub);
            self.add_compat_depth(1);
            self.expect_template_substitution_end()?;
        }
    }

    fn append_template_site_part(
        &mut self,
        constant: u32,
        cooked: Option<JsString>,
        raw: JsString,
    ) -> Result<(), Error> {
        if self.is_summary() {
            return Ok(());
        }
        let constant = usize::try_from(constant)
            .map_err(|_| Error::internal("template constant index did not fit usize"))?;
        let Some(HirConstant::TemplateObject(site)) =
            self.current_ir_mut().constants.get_mut(constant)
        else {
            return Err(Error::internal(
                "template site constant lost its structural payload",
            ));
        };
        site.cooked.push(cooked);
        site.raw.push(raw);
        Ok(())
    }

    fn expect_template_substitution_end(&mut self) -> Result<(), Error> {
        if !self.is_punctuator(Punctuator::RightBrace) {
            return Err(self.syntax_here("expected '}' after template expression"));
        }
        self.advance_with_goal(LexicalGoal::TemplateContinuation)
    }

    fn finish_template_expression(&mut self) {
        self.clear_tail_refs();
        self.anonymous_function_definition = None;
    }
}
