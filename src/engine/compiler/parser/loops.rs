//! For, while, do, for-in, for-of and for-await-of grammar emitting Register HIR.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{
    ExecutionKind, HirOp, HirRegionKind, HirTerminator, IdentAccess, PrivateAccess, SuperPutOp,
    VReg, VRegRange,
};
use crate::engine::compiler::lexer::{Keyword, Punctuator, TokenKind};
use crate::engine::compiler::model::scope::{ScopeId, ScopeKind};
use crate::engine::compiler::parser::context::{
    BreakControlKind, ForAssignmentDeclaration, ForAssignmentTargetInfo, ForIterationKind,
    IdentifierReference, InMode, MemberReference, Parser, StatementCompletion, StatementPosition,
};
use crate::engine::compiler::parser::diagnostics::{IdentifierContext, source_offset};
use crate::engine::compiler::stack_guard::ParserStackFrame;

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn parse_while_statement(
        &mut self,
        completion: StatementCompletion,
        label_name: Option<String>,
    ) -> Result<(), Error> {
        self.advance()?;
        if matches!(completion, StatementCompletion::Eval) {
            self.set_eval_ret_undefined()?;
        }

        let cond_bb = self.alloc_block();
        let body_bb = self.alloc_block();
        let exit_bb = self.alloc_block();
        self.push_loop_control(label_name, exit_bb, cond_bb);
        self.seal_with_goto(cond_bb, &[]);

        self.switch_to_block(cond_bb);
        self.expect_punctuator(Punctuator::LeftParen)?;
        self.parse_expression()?;
        let cond = self.pop_val()?;
        self.expect_punctuator(Punctuator::RightParen)?;
        self.terminate(
            HirTerminator::Branch {
                cond,
                then_block: body_bb,
                then_args: VRegRange::EMPTY,
                else_block: exit_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        let weight = self.enter_recursion(ParserStackFrame::StatementHead)?;
        self.switch_to_block(body_bb);
        self.parse_statement_or_decl(completion, StatementPosition::Single)?;
        self.leave_recursion(weight);
        self.seal_with_goto(cond_bb, &[]);

        self.switch_to_block(exit_bb);
        let _ = self.pop_break_control()?;
        self.finish_control_statement();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_do_while_statement(
        &mut self,
        completion: StatementCompletion,
        label_name: Option<String>,
    ) -> Result<(), Error> {
        self.advance()?;
        let weight = self.enter_recursion(ParserStackFrame::StatementHead)?;

        let body_bb = self.alloc_block();
        let cond_bb = self.alloc_block();
        let exit_bb = self.alloc_block();
        self.push_loop_control(label_name, exit_bb, cond_bb);
        self.seal_with_goto(body_bb, &[]);

        self.switch_to_block(body_bb);
        if matches!(completion, StatementCompletion::Eval) {
            self.set_eval_ret_undefined()?;
        }
        self.parse_statement_or_decl(completion, StatementPosition::Single)?;
        self.seal_with_goto(cond_bb, &[]);

        self.switch_to_block(cond_bb);
        if !matches!(self.current().kind, TokenKind::Keyword(Keyword::While)) {
            return Err(self.syntax_here("expecting '\u{FFFD}"));
        }
        self.advance()?;
        self.expect_punctuator(Punctuator::LeftParen)?;
        self.parse_expression()?;
        let cond = self.pop_val()?;
        self.expect_punctuator(Punctuator::RightParen)?;
        self.consume_punctuator(Punctuator::Semicolon)?;
        self.terminate(
            HirTerminator::Branch {
                cond,
                then_block: body_bb,
                then_args: VRegRange::EMPTY,
                else_block: exit_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        self.switch_to_block(exit_bb);
        let _ = self.pop_break_control()?;
        self.leave_recursion(weight);
        self.finish_control_statement();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_for_statement(
        &mut self,
        completion: StatementCompletion,
        label_name: Option<String>,
    ) -> Result<(), Error> {
        self.advance()?;
        if matches!(completion, StatementCompletion::Eval) {
            self.set_eval_ret_undefined()?;
        }
        let is_for_await = matches!(self.current().kind, TokenKind::Keyword(Keyword::Await));
        if is_for_await {
            if !matches!(
                self.current_ir().execution_kind,
                ExecutionKind::Async | ExecutionKind::AsyncGenerator
            ) {
                return Err(self.syntax_here("for await is only valid in asynchronous functions"));
            }
            self.advance()?;
        }
        let classic_head = !is_for_await && self.for_head_has_top_level_semicolon();
        self.expect_punctuator(Punctuator::LeftParen)?;
        let outer_scope = self.current_ir().context.current_scope;
        let scope = self.push_scope(ScopeKind::For);

        if !classic_head {
            return self.parse_for_in_of_statement(
                completion,
                label_name,
                outer_scope,
                scope,
                is_for_await,
            );
        }

        if !self.is_punctuator(Punctuator::Semicolon) {
            if self.lexical_declaration_ahead(true)? {
                self.parse_lexical_declarations_with_in(InMode::Disallow)?;
            } else if matches!(self.current().kind, TokenKind::Keyword(Keyword::Var)) {
                self.advance()?;
                self.parse_var_declarations_with_in(InMode::Disallow)?;
            } else {
                self.parse_expression_no_in()?;
                let _ = self.pop_val()?;
            }
            self.emit_scope_closures(scope, outer_scope)?;
        }
        self.expect_punctuator(Punctuator::Semicolon)?;

        let test_bb = self.alloc_block();
        let body_bb = self.alloc_block();
        let exit_bb = self.alloc_block();
        self.seal_with_goto(test_bb, &[]);

        let has_test = !self.is_punctuator(Punctuator::Semicolon);
        if has_test {
            self.switch_to_block(test_bb);
            self.parse_expression()?;
            let cond = self.pop_val()?;
            self.terminate(
                HirTerminator::Branch {
                    cond,
                    then_block: body_bb,
                    then_args: VRegRange::EMPTY,
                    else_block: exit_bb,
                    else_args: VRegRange::EMPTY,
                },
                None,
            );
        } else {
            self.switch_to_block(test_bb);
            self.seal_with_goto(body_bb, &[]);
        }
        self.expect_punctuator(Punctuator::Semicolon)?;

        let has_update = !self.is_punctuator(Punctuator::RightParen);
        let continue_bb = if has_update {
            let update_bb = self.alloc_block();
            self.switch_to_block(update_bb);
            self.parse_expression()?;
            let _ = self.pop_val()?;
            self.seal_with_goto(test_bb, &[]);
            update_bb
        } else if has_test {
            test_bb
        } else {
            body_bb
        };
        self.expect_punctuator(Punctuator::RightParen)?;

        self.push_loop_control(label_name, exit_bb, continue_bb);
        let weight = self.enter_recursion(ParserStackFrame::StatementHead)?;
        self.switch_to_block(body_bb);
        self.parse_statement_or_decl(completion, StatementPosition::Single)?;
        self.leave_recursion(weight);
        // Normal fallthrough closes the current per-iteration binding cell;
        // `continue` jumps straight to `continue_bb` matching QuickJS.
        self.emit_scope_closures(scope, outer_scope)?;
        self.seal_with_goto(continue_bb, &[]);

        self.switch_to_block(exit_bb);
        let _ = self.pop_break_control()?;
        self.finish_control_statement();
        self.pop_scope(scope)?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_for_in_of_statement(
        &mut self,
        completion: StatementCompletion,
        label_name: Option<String>,
        outer_scope: ScopeId,
        scope: ScopeId,
        is_for_await: bool,
    ) -> Result<(), Error> {
        let probed_kind = self.for_iteration_kind_ahead();
        let iteration_hint = probed_kind.unwrap_or(ForIterationKind::In);
        if is_for_await && probed_kind == Some(ForIterationKind::In) {
            return Err(self.syntax_here("'for await' loop should be used with 'of'"));
        }

        let outer_region = self.current_region();
        let (iter_var, loop_region) = if iteration_hint == ForIterationKind::Of {
            let iter = self.acquire_iter_var()?;
            let reg = self.current_ir_mut().hir.push_region(
                outer_region,
                HirRegionKind::Iterator { iter },
                None,
            );
            (Some(iter), reg)
        } else {
            (None, outer_region)
        };

        let rhs_bb = self.alloc_block_in(outer_region);
        let assign_bb = self.alloc_block_in(loop_region);
        let item_val = self.current_ir_mut().hir.add_block_param(assign_bb);
        let body_bb = self.alloc_block_in(loop_region);
        let next_bb = self.alloc_block_in(loop_region);
        let break_bb = self.alloc_block_in(outer_region);
        let exit_bb = self.alloc_block_in(outer_region);

        // Entry jumps to `rhs_bb` first.
        self.seal_with_goto(rhs_bb, &[]);

        // Parse LHS assignment fragment in `assign_bb` receiving `item_val`.
        self.switch_to_block(assign_bb);
        if let Some(iter) = iter_var {
            self.push_for_of_assignment_fragment_control(outer_region, iter);
        }
        let target =
            self.parse_for_iteration_assignment_target(item_val, iteration_hint, is_for_await)?;
        if iter_var.is_some() {
            self.pop_for_of_assignment_fragment_control()?;
        }
        self.seal_with_goto(body_bb, &[]);

        // Parse optional Annex B var initializer and RHS in `rhs_bb`.
        self.switch_to_block(rhs_bb);
        let has_initializer = if self.consume_punctuator(Punctuator::Equal)? {
            match iteration_hint {
                ForIterationKind::In => {
                    self.with_in_mode(InMode::Disallow, Self::parse_assignment)?;
                }
                ForIterationKind::Of => self.parse_assignment_allow_in()?,
            }
            let init_val = self.pop_val()?;
            if iteration_hint == ForIterationKind::In
                && target.declaration == ForAssignmentDeclaration::Var
                && !self.current_ir().strict
                && !target.is_destructuring
            {
                let initializer = target
                    .var_initializer
                    .as_ref()
                    .ok_or_else(|| Error::internal("for-in var initializer lost its binding"))?;
                self.emit_ident_write(
                    initializer.name,
                    initializer.span,
                    initializer.scope,
                    IdentAccess::Put,
                    init_val,
                    None,
                )?;
            }
            true
        } else {
            false
        };

        let iteration_kind = if probed_kind.is_none() {
            return Err(self.syntax_here("expected 'of' or 'in' in for control expression"));
        } else if self.is_for_of_keyword() {
            ForIterationKind::Of
        } else if matches!(self.current().kind, TokenKind::Keyword(Keyword::In)) {
            ForIterationKind::In
        } else {
            return Err(self.syntax_here("expected 'of' or 'in' in for control expression"));
        };
        if iteration_kind != iteration_hint {
            return Err(Error::internal("for-in/of delimiter probe drifted"));
        }
        if is_for_await && iteration_kind != ForIterationKind::Of {
            return Err(self.syntax_here("'for await' loop should be used with 'of'"));
        }
        if has_initializer
            && (iteration_kind == ForIterationKind::Of
                || target.declaration != ForAssignmentDeclaration::Var
                || self.current_ir().strict
                || target.is_destructuring)
        {
            return Err(self.syntax_here(format!(
                "a declaration in the head of a for-{} loop can't have an initializer",
                if iteration_kind == ForIterationKind::Of {
                    "of"
                } else {
                    "in"
                }
            )));
        }

        self.advance_expression_start()?;
        if iteration_kind == ForIterationKind::Of {
            self.parse_assignment_allow_in()?;
        } else {
            self.parse_expression()?;
        }
        let iterable = self.pop_val()?;
        self.emit_scope_closures(scope, outer_scope)?;

        let for_in_enum = match (iteration_kind, is_for_await) {
            (ForIterationKind::In, false) => {
                let (_, e) = self.emit_val_op_at(HirOp::ForInStart(iterable), None);
                Some(e)
            }
            (ForIterationKind::Of, false) => {
                let iter = iter_var.expect("for-of has iter_var");
                self.emit_void_at(
                    HirOp::IterStart {
                        iter,
                        iterable,
                        generic: false,
                    },
                    None,
                );
                None
            }
            (ForIterationKind::Of, true) => {
                let iter = iter_var.expect("for-await-of has iter_var");
                self.emit_void_at(HirOp::IterStartAsync { iter, iterable }, None);
                None
            }
            (ForIterationKind::In, true) => {
                return Err(Error::internal("for-await retained a for-in iterator"));
            }
        };
        self.seal_with_goto(next_bb, &[]);
        self.expect_punctuator(Punctuator::RightParen)?;

        // Body runs inside `loop_region`.
        self.switch_to_block(body_bb);
        match iteration_kind {
            ForIterationKind::In => {
                self.push_for_in_control(label_name, outer_scope, break_bb, next_bb);
            }
            ForIterationKind::Of => {
                self.push_for_of_control(
                    label_name,
                    outer_scope,
                    outer_region,
                    iter_var.expect("for-of iter"),
                    break_bb,
                    next_bb,
                );
            }
        }
        let weight = self.enter_recursion(ParserStackFrame::StatementHead)?;
        self.parse_statement_or_decl(completion, StatementPosition::Single)?;
        self.leave_recursion(weight);
        self.emit_scope_closures(scope, outer_scope)?;
        self.seal_with_goto(next_bb, &[]);

        // Step block (`next_bb`).
        self.switch_to_block(next_bb);
        match (iteration_kind, is_for_await) {
            (ForIterationKind::In, false) => {
                let iter_enum = for_in_enum.expect("for-in enum");
                self.terminate(
                    HirTerminator::ForInNext {
                        iter: iter_enum,
                        body_block: assign_bb,
                        done_block: exit_bb,
                    },
                    None,
                );
            }
            (ForIterationKind::Of, false) => {
                let iter = iter_var.expect("for-of iter");
                let done_dst = self.current_ir_mut().hir.fresh_vreg();
                let (_, val) = self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, None);
                let assign_args = self.current_ir_mut().hir.push_args(&[val]);
                self.terminate(
                    HirTerminator::Branch {
                        cond: done_dst,
                        then_block: break_bb,
                        then_args: VRegRange::EMPTY,
                        else_block: assign_bb,
                        else_args: assign_args,
                    },
                    None,
                );
            }
            (ForIterationKind::Of, true) => {
                let iter = iter_var.expect("for-await-of iter");
                let (_, prom) = self.emit_val_op_at(HirOp::IterNextRaw { iter }, None);
                let (_, settled) = self.emit_val_op_at(HirOp::Await(prom), None);
                let done_dst = self.current_ir_mut().hir.fresh_vreg();
                let (_, val) = self.emit_val_op_at(
                    HirOp::IterResult {
                        iter,
                        settled,
                        done_dst,
                    },
                    None,
                );
                let assign_args = self.current_ir_mut().hir.push_args(&[val]);
                self.terminate(
                    HirTerminator::Branch {
                        cond: done_dst,
                        then_block: break_bb,
                        then_args: VRegRange::EMPTY,
                        else_block: assign_bb,
                        else_args: assign_args,
                    },
                    None,
                );
            }
            (ForIterationKind::In, true) => {
                return Err(Error::internal("for-await advanced a for-in iterator"));
            }
        }

        // Break / close tail (`break_bb` -> `exit_bb`).
        self.switch_to_block(break_bb);
        if let Some(iter) = iter_var {
            self.emit_void_at(HirOp::IterClose(iter), None);
        }
        self.seal_with_goto(exit_bb, &[]);

        self.switch_to_block(exit_bb);
        let control = self.pop_break_control()?;
        let expected_kind = match iteration_kind {
            ForIterationKind::In => BreakControlKind::ForIn,
            ForIterationKind::Of => BreakControlKind::ForOf,
        };
        if control.kind != expected_kind {
            return Err(Error::internal("for-in/of control stack is unbalanced"));
        }
        self.finish_control_statement();
        if let Some(iter) = iter_var {
            self.release_iter_var(iter);
        }
        self.pop_scope(scope)?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_for_iteration_assignment_target(
        &mut self,
        item_val: VReg,
        iteration_kind: ForIterationKind,
        is_for_await: bool,
    ) -> Result<ForAssignmentTargetInfo, Error> {
        if self.for_array_assignment_pattern_ahead(iteration_kind) {
            self.push_val(item_val);
            return self.parse_for_array_assignment_pattern(iteration_kind);
        }
        if self.for_object_assignment_pattern_ahead(iteration_kind) {
            self.push_val(item_val);
            return self.parse_for_object_assignment_pattern(iteration_kind);
        }

        if self.lexical_declaration_ahead(true)? {
            let is_const = matches!(self.current().kind, TokenKind::Keyword(Keyword::Const));
            self.advance()?;
            if self.is_punctuator(Punctuator::LeftBracket) {
                self.push_val(item_val);
                return self.parse_for_array_binding_pattern(
                    iteration_kind,
                    ForAssignmentDeclaration::Lexical,
                    is_const,
                );
            }
            if matches!(
                self.current().kind,
                TokenKind::Punctuator(Punctuator::LeftBrace)
            ) {
                self.push_val(item_val);
                return self.parse_for_object_binding_pattern(
                    iteration_kind,
                    ForAssignmentDeclaration::Lexical,
                    is_const,
                );
            }
            let token = *self.current();
            let TokenKind::Identifier(identifier) = token.kind else {
                return Err(self.syntax_here("variable name expected"));
            };
            self.validate_identifier_reservation(
                &identifier,
                token.span,
                self.current_ir().strict,
                IdentifierContext::Variable,
            )?;
            let name = self.intern_identifier(&identifier);
            let strict = self.current_ir().strict;
            self.advance()?;
            if strict && matches!(self.names.name(name), "eval" | "arguments") {
                return Err(Error::syntax(
                    "invalid variable name in strict mode",
                    self.current().span,
                ));
            }
            if self.names.name(name) == "let" {
                return Err(Error::syntax(
                    "invalid lexical variable name",
                    self.current().span,
                ));
            }
            self.register_lexical_binding(name, token.span, self.current().span, is_const, false)?;
            let scope = self.current_ir().context.current_scope;
            self.emit_ident_write(
                name,
                token.span,
                scope,
                IdentAccess::Initialize,
                item_val,
                Some(source_offset(token.span)?),
            )?;
            return Ok(ForAssignmentTargetInfo {
                declaration: ForAssignmentDeclaration::Lexical,
                var_initializer: None,
                is_destructuring: false,
            });
        }

        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Var)) {
            self.advance()?;
            if self.is_punctuator(Punctuator::LeftBracket) {
                self.push_val(item_val);
                return self.parse_for_array_binding_pattern(
                    iteration_kind,
                    ForAssignmentDeclaration::Var,
                    false,
                );
            }
            if matches!(
                self.current().kind,
                TokenKind::Punctuator(Punctuator::LeftBrace)
            ) {
                self.push_val(item_val);
                return self.parse_for_object_binding_pattern(
                    iteration_kind,
                    ForAssignmentDeclaration::Var,
                    false,
                );
            }
            let token = *self.current();
            let TokenKind::Identifier(identifier) = token.kind else {
                return Err(self.syntax_here("variable name expected"));
            };
            self.validate_identifier_reservation(
                &identifier,
                token.span,
                self.current_ir().strict,
                IdentifierContext::Variable,
            )?;
            let strict = self.current_ir().strict;
            let name = self.intern_identifier(&identifier);
            self.advance()?;
            if strict && matches!(self.names.name(name), "eval" | "arguments") {
                return Err(Error::syntax(
                    "invalid variable name in strict mode",
                    self.current().span,
                ));
            }
            self.register_var_binding(name, token.span, self.current().span)?;
            let scope = self.current_ir().context.current_scope;
            let initializer = IdentifierReference {
                name,
                span: token.span,
                scope,
            };
            self.emit_ident_write(
                name,
                token.span,
                scope,
                IdentAccess::Put,
                item_val,
                Some(source_offset(token.span)?),
            )?;
            return Ok(ForAssignmentTargetInfo {
                declaration: ForAssignmentDeclaration::Var,
                var_initializer: Some(initializer),
                is_destructuring: false,
            });
        }

        let async_span = match &self.current().kind {
            TokenKind::Identifier(identifier) if self.is_unescaped_name(identifier, "async") => {
                Some(self.current().span)
            }
            _ => None,
        };
        if let Some(async_span) = async_span
            && !is_for_await
            && self.next_token_is_for_of_keyword()
        {
            return Err(Error::syntax(
                "'for of' expression cannot start with 'async'",
                async_span,
            ));
        }
        self.parse_left_hand_side_expression()?;
        if self.current_ir().context.last_optional_chain.is_some() {
            return Err(self.syntax_here("invalid for in/of left hand-side"));
        }
        if let Some(target) = self.take_tail_identifier_reference()? {
            self.validate_identifier_assignment_target(&target)?;
            self.emit_ident_write(
                target.name,
                target.span,
                target.scope,
                IdentAccess::Put,
                item_val,
                None,
            )?;
            return Ok(ForAssignmentTargetInfo {
                declaration: ForAssignmentDeclaration::Assignment,
                var_initializer: None,
                is_destructuring: false,
            });
        }
        let Some(target) = self.take_tail_member_reference()? else {
            return Err(self.syntax_here("invalid for in/of left hand-side"));
        };
        self.emit_for_of_member_put(target, item_val)?;
        Ok(ForAssignmentTargetInfo {
            declaration: ForAssignmentDeclaration::Assignment,
            var_initializer: None,
            is_destructuring: false,
        })
    }

    pub(in crate::engine::compiler) fn emit_for_of_member_put(
        &mut self,
        target: MemberReference,
        val: VReg,
    ) -> Result<(), Error> {
        match target {
            MemberReference::Field { obj, key, site } => {
                self.emit_void_at(
                    HirOp::PutField {
                        obj,
                        name: key,
                        val,
                    },
                    Some(site),
                );
            }
            MemberReference::Computed { obj, key, site } => {
                self.emit_void_at(HirOp::PutElem { obj, key, val }, Some(site));
            }
            MemberReference::Super {
                recv,
                base,
                key,
                site,
            } => {
                if self.is_summary() {
                    self.emit_void_at(HirOp::PutSuperValue(0), Some(site));
                } else {
                    let idx = u32::try_from(self.current_ir().hir.cold.super_puts.len()).map_err(
                        |_| Error::new(ErrorKind::JsInternal, "too many compiler operands"),
                    )?;
                    self.current_ir_mut().hir.cold.super_puts.push(SuperPutOp {
                        recv,
                        base,
                        key,
                        val,
                    });
                    self.emit_void_at(HirOp::PutSuperValue(idx), Some(site));
                }
            }
            MemberReference::Private {
                obj,
                name,
                span,
                scope,
                site,
            } => {
                self.emit_private_field_operation(
                    name,
                    span,
                    scope,
                    PrivateAccess::Put,
                    obj,
                    val,
                    site,
                )?;
            }
        }
        Ok(())
    }
}
