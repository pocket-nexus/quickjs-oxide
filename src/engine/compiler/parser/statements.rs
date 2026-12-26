//! Statement and declaration-list grammar emitting Register HIR directly.

use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    BlockId, ClassInitializerKind, CmpOp, FunctionKind, HirConstant, HirInsn, HirOp, HirRegionKind,
    HirTerminator, IdentAccess, VRegRange,
};
use crate::engine::compiler::lexer::{Keyword, Punctuator, TokenKind};
use crate::engine::compiler::model::bindings::SyntheticLocalKind;
use crate::engine::compiler::model::scope::ScopeKind;
use crate::engine::compiler::parser::context::{
    BreakControlKind, ForAssignmentDeclaration, InMode, ModuleDeclarationExport, Parser,
    StatementCompletion, StatementPosition,
};
use crate::engine::compiler::parser::diagnostics::{IdentifierContext, source_offset};
use crate::engine::compiler::stack_guard::ParserStackFrame;
use crate::engine::value::{JsString, PrimitiveValue as Value};

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn parse_script_body(&mut self) -> Result<(), Error> {
        while !self.at_eof() {
            self.parse_statement_or_decl(
                StatementCompletion::Eval,
                StatementPosition::ProgramBody,
            )?;
        }

        let ret_local = self.eval_ret_local()?;
        let (_, ret_val) = self.emit_val_op_at(
            HirOp::GetLocal {
                local: ret_local,
                check: false,
            },
            None,
        );
        self.terminate(HirTerminator::Return(ret_val), None);
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_function_body(&mut self) -> Result<(), Error> {
        while !self.is_punctuator(Punctuator::RightBrace) {
            if self.at_eof() {
                return Err(self.syntax_here("unterminated function body"));
            }
            self.parse_statement_or_decl(
                StatementCompletion::Discard,
                StatementPosition::FunctionBody,
            )?;
        }

        let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
        if self.current_ir().derived_class_constructor {
            let this_local = self
                .current_ir()
                .this_local
                .ok_or_else(|| Error::internal("derived constructor has no this binding"))?;
            self.terminate(
                HirTerminator::ReturnDerived {
                    val: undef,
                    this_local,
                },
                None,
            );
        } else {
            self.terminate(HirTerminator::Return(undef), None);
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_statement_or_decl(
        &mut self,
        completion: StatementCompletion,
        position: StatementPosition,
    ) -> Result<(), Error> {
        if self.consume_punctuator(Punctuator::Semicolon)? {
            return Ok(());
        }

        if self.lexical_declaration_ahead(position.allows_other_declaration())? {
            return match position {
                StatementPosition::FunctionBody
                | StatementPosition::ProgramBody
                | StatementPosition::NestedList => self.parse_lexical_statement(),
                StatementPosition::AnnexBIfArm
                | StatementPosition::AnnexBLabelBody
                | StatementPosition::Single => Err(self
                    .syntax_here("lexical declarations can't appear in single-statement context")),
            };
        }

        let annex_b_function_allowed = matches!(
            position,
            StatementPosition::AnnexBIfArm | StatementPosition::AnnexBLabelBody
        );
        if !position.allows_other_declaration()
            && self.restricted_function_declaration_ahead(annex_b_function_allowed)?
        {
            return Err(
                self.syntax_here("function declarations can't appear in single-statement context")
            );
        }

        if let Some(label_name) = self.label_ahead() {
            return self.parse_labeled_statement(completion, label_name, position);
        }

        match self.current().kind {
            TokenKind::Punctuator(Punctuator::LeftBrace) => self.parse_block_statement(completion),
            TokenKind::Keyword(Keyword::If) => self.parse_if_statement(completion),
            TokenKind::Keyword(Keyword::While) => self.parse_while_statement(completion, None),
            TokenKind::Keyword(Keyword::Do) => self.parse_do_while_statement(completion, None),
            TokenKind::Keyword(Keyword::For) => self.parse_for_statement(completion, None),
            TokenKind::Keyword(Keyword::Switch) => self.parse_switch_statement(completion),
            TokenKind::Keyword(Keyword::Try) => self.parse_try_statement(completion),
            TokenKind::Keyword(Keyword::With) => self.parse_with_statement(completion),
            TokenKind::Keyword(Keyword::Break) => self.parse_loop_jump_statement(false),
            TokenKind::Keyword(Keyword::Continue) => self.parse_loop_jump_statement(true),
            TokenKind::Keyword(Keyword::Function) => {
                self.parse_hoistable_function_declaration(position)
            }
            TokenKind::Identifier(_) if self.async_function_ahead() => {
                self.parse_hoistable_function_declaration(position)
            }
            TokenKind::Keyword(Keyword::Class) => {
                if position.allows_other_declaration() {
                    self.parse_class_declaration()
                } else {
                    Err(self
                        .syntax_here("class declarations can't appear in single-statement context"))
                }
            }
            TokenKind::Keyword(Keyword::Var) => self.parse_var_statement(),
            TokenKind::Keyword(Keyword::Return) => {
                if matches!(
                    self.current_ir().kind,
                    FunctionKind::Script | FunctionKind::Module | FunctionKind::Eval(_)
                ) {
                    Err(self.syntax_here("return not in a function"))
                } else {
                    self.parse_return_statement()
                }
            }
            TokenKind::Keyword(Keyword::Throw) => self.parse_throw_statement(),
            TokenKind::Keyword(Keyword::Debugger) => self.parse_debugger_statement(),
            TokenKind::Keyword(keyword @ (Keyword::Enum | Keyword::Export | Keyword::Extends)) => {
                Err(self.syntax_here(format!("unsupported keyword: {}", keyword.as_str())))
            }
            _ => self.parse_expression_statement(completion),
        }
    }

    pub(in crate::engine::compiler) fn parse_debugger_statement(&mut self) -> Result<(), Error> {
        self.advance()?;
        self.consume_statement_terminator()
    }

    pub(in crate::engine::compiler) fn parse_hoistable_function_declaration(
        &mut self,
        position: StatementPosition,
    ) -> Result<(), Error> {
        if matches!(self.current_ir().kind, FunctionKind::Script)
            && position == StatementPosition::ProgramBody
        {
            self.parse_program_function_declaration()
        } else if matches!(self.current_ir().kind, FunctionKind::Module)
            && position == StatementPosition::ProgramBody
        {
            self.parse_module_function_declaration(ModuleDeclarationExport::None)
        } else if matches!(self.current_ir().kind, FunctionKind::Eval(_))
            && position == StatementPosition::ProgramBody
        {
            self.parse_eval_program_function_declaration()
        } else if matches!(
            self.current_ir().kind,
            FunctionKind::Ordinary | FunctionKind::Method | FunctionKind::Arrow
        ) && position == StatementPosition::FunctionBody
        {
            self.parse_function_body_declaration()
        } else if matches!(
            position,
            StatementPosition::NestedList
                | StatementPosition::AnnexBIfArm
                | StatementPosition::AnnexBLabelBody
        ) {
            self.parse_annex_b_function_declaration()
        } else {
            Err(self.syntax_here("function declarations can't appear in single-statement context"))
        }
    }

    pub(in crate::engine::compiler) fn parse_labeled_statement(
        &mut self,
        completion: StatementCompletion,
        label_name: String,
        position: StatementPosition,
    ) -> Result<(), Error> {
        if self
            .current_ir()
            .context
            .break_controls
            .iter()
            .any(|control| control.label_name.as_deref() == Some(label_name.as_str()))
        {
            return Err(self.syntax_here("duplicate label name"));
        }

        self.advance()?;
        self.expect_punctuator(Punctuator::Colon)?;
        let label_weight = self.enter_recursion(ParserStackFrame::Label)?;
        let result = self.parse_labeled_statement_body(completion, position, label_name);
        if result.is_ok() {
            self.leave_recursion(label_weight);
        }
        result
    }

    fn parse_labeled_statement_body(
        &mut self,
        completion: StatementCompletion,
        position: StatementPosition,
        label_name: String,
    ) -> Result<(), Error> {
        match self.current().kind {
            TokenKind::Keyword(Keyword::While) => {
                self.parse_while_statement(completion, Some(label_name))
            }
            TokenKind::Keyword(Keyword::Do) => {
                self.parse_do_while_statement(completion, Some(label_name))
            }
            TokenKind::Keyword(Keyword::For) => {
                self.parse_for_statement(completion, Some(label_name))
            }
            _ => self.parse_labeled_regular_body(completion, position, label_name),
        }
    }

    fn parse_labeled_regular_body(
        &mut self,
        completion: StatementCompletion,
        position: StatementPosition,
        label_name: String,
    ) -> Result<(), Error> {
        let break_bb = self.alloc_block();
        self.push_break_control(
            BreakControlKind::RegularStatement,
            Some(label_name),
            break_bb,
            BlockId::NONE,
        );
        let body_position = if !self.current_ir().strict && position.allows_labelled_annex_b() {
            StatementPosition::AnnexBLabelBody
        } else {
            StatementPosition::Single
        };
        self.parse_statement_or_decl(completion, body_position)?;
        self.seal_with_goto(break_bb, &[]);
        self.switch_to_block(break_bb);
        let _ = self.pop_break_control()?;
        self.finish_control_statement();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_block_statement(
        &mut self,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.advance()?;
        if self.is_punctuator(Punctuator::RightBrace) {
            return self.advance();
        }
        self.parse_recursion(ParserStackFrame::Block, |parser| {
            parser.parse_block_statement_body(completion)
        })
    }

    fn parse_block_statement_body(&mut self, completion: StatementCompletion) -> Result<(), Error> {
        let scope = self.push_scope(ScopeKind::Block);
        while !self.is_punctuator(Punctuator::RightBrace) {
            self.parse_statement_or_decl(completion, StatementPosition::NestedList)?;
        }
        self.advance()?;
        self.pop_scope(scope)
    }

    /// Parses `with (expr) stmt` so early syntax and binding errors inside the
    /// header expression and body are reported in QuickJS order before backend
    /// lowering rejects `with` as unsupported (`TARGET-WITH-001` in
    /// `docs/deviations.md`). In strict mode, `with` remains an immediate
    /// syntax error at the keyword itself.
    pub(in crate::engine::compiler) fn parse_with_statement(
        &mut self,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let with_span = self.current().span;
        if self.current_ir().strict {
            return Err(Error::syntax("invalid keyword: with", with_span));
        }
        self.advance()?;
        self.expect_punctuator(Punctuator::LeftParen)?;
        self.parse_expression()?;
        let obj = self.pop_val()?;
        self.expect_punctuator(Punctuator::RightParen)?;
        let _ = self.emit_val_op_at(
            crate::engine::compiler::hir::HirOp::Unary {
                op: crate::engine::compiler::hir::UnaryOp::ToObject,
                src: obj,
            },
            None,
        );

        let scope = self.push_scope(ScopeKind::With);
        self.current_ir_mut().has_with_statement = true;
        if matches!(completion, StatementCompletion::Eval) {
            self.set_eval_ret_undefined()?;
        }
        // The `with (head)` prefix is consumed; charge at the body token.
        let weight = self.enter_recursion(ParserStackFrame::StatementHead)?;
        let result = self.parse_statement_or_decl(completion, StatementPosition::Single);
        if result.is_ok() {
            self.leave_recursion(weight);
        }
        result?;
        self.pop_scope(scope)
    }

    pub(in crate::engine::compiler) fn parse_if_statement(
        &mut self,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.advance()?;
        let scope = self.push_scope(ScopeKind::If);
        if matches!(completion, StatementCompletion::Eval) {
            self.set_eval_ret_undefined()?;
        }
        self.expect_punctuator(Punctuator::LeftParen)?;
        self.parse_expression()?;
        let cond = self.pop_val()?;
        self.expect_punctuator(Punctuator::RightParen)?;

        let then_bb = self.alloc_block();
        let else_bb = self.alloc_block();
        let merge_bb = self.alloc_block();
        self.terminate(
            HirTerminator::Branch {
                cond,
                then_block: then_bb,
                then_args: VRegRange::EMPTY,
                else_block: else_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        let branch_position = if self.current_ir().strict {
            StatementPosition::Single
        } else {
            StatementPosition::AnnexBIfArm
        };
        let weight = self.enter_recursion(ParserStackFrame::StatementHead)?;
        self.switch_to_block(then_bb);
        self.parse_statement_or_decl(completion, branch_position)?;
        self.seal_with_goto(merge_bb, &[]);

        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Else)) {
            self.advance()?;
            self.switch_to_block(else_bb);
            self.parse_statement_or_decl(completion, branch_position)?;
            self.seal_with_goto(merge_bb, &[]);
        } else {
            self.switch_to_block(else_bb);
            self.seal_with_goto(merge_bb, &[]);
        }
        self.leave_recursion(weight);

        self.switch_to_block(merge_bb);
        self.finish_control_statement();
        self.pop_scope(scope)?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_switch_statement(
        &mut self,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.advance()?;
        if matches!(completion, StatementCompletion::Eval) {
            self.set_eval_ret_undefined()?;
        }
        self.expect_punctuator(Punctuator::LeftParen)?;
        self.parse_expression()?;
        let disc = self.pop_val()?;
        self.expect_punctuator(Punctuator::RightParen)?;

        let scope = self.push_scope(ScopeKind::Switch);
        let break_bb = self.alloc_block();
        self.push_break_control(BreakControlKind::Switch, None, break_bb, BlockId::NONE);
        self.expect_punctuator(Punctuator::LeftBrace)?;

        // In Register HIR, `disc` dominates all case-test blocks, so we never
        // duplicate or drop it on a stack.
        let mut pending_no_match: Option<BlockId> = None;
        let mut default_bb: Option<BlockId> = None;
        let mut has_clause = false;
        let mut head_weight: Option<u64> = None;

        while !self.is_punctuator(Punctuator::RightBrace) {
            match self.current().kind {
                TokenKind::Keyword(Keyword::Case) => {
                    has_clause = true;
                    let fallthrough_from = if pending_no_match.is_some() {
                        Some(self.current_block())
                    } else {
                        None
                    };
                    let test_bb = if let Some(prev_no_match) = pending_no_match.take() {
                        prev_no_match
                    } else {
                        let bb = self.alloc_block();
                        self.seal_with_goto(bb, &[]);
                        bb
                    };
                    self.switch_to_block(test_bb);
                    let body_bb = self.alloc_block();
                    if !self.is_summary()
                        && let Some(prev_body) = fallthrough_from
                        && !self.current_ir().hir.blocks[prev_body.index()].is_terminated()
                    {
                        self.current_ir_mut().hir.blocks[prev_body.index()].term =
                            HirTerminator::Goto {
                                target: body_bb,
                                args: VRegRange::EMPTY,
                            };
                    }

                    loop {
                        self.advance()?;
                        self.add_compat_depth(1);
                        self.parse_expression()?;
                        let case_val = self.pop_val()?;
                        self.sub_compat_depth(1);
                        self.expect_punctuator(Punctuator::Colon)?;
                        let (_, eq) = self.emit_val_op_at(
                            HirOp::Compare {
                                op: CmpOp::StrictEq,
                                lhs: disc,
                                rhs: case_val,
                            },
                            None,
                        );
                        let next_test = self.alloc_block();
                        self.terminate(
                            HirTerminator::Branch {
                                cond: eq,
                                then_block: body_bb,
                                then_args: VRegRange::EMPTY,
                                else_block: next_test,
                                else_args: VRegRange::EMPTY,
                            },
                            None,
                        );
                        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Case)) {
                            self.switch_to_block(next_test);
                        } else {
                            pending_no_match = Some(next_test);
                            self.switch_to_block(body_bb);
                            break;
                        }
                    }
                }
                TokenKind::Keyword(Keyword::Default) => {
                    has_clause = true;
                    self.advance()?;
                    self.expect_punctuator(Punctuator::Colon)?;
                    if default_bb.is_some() {
                        return Err(self.syntax_here("duplicate default"));
                    }
                    let def_bb = self.alloc_block();
                    if pending_no_match.is_none() {
                        // First clause is `default:`: jump around it until all
                        // case tests finish, unless no cases follow.
                        let next_test = self.alloc_block();
                        self.seal_with_goto(next_test, &[]);
                        pending_no_match = Some(next_test);
                    } else {
                        // Fall through from previous clause body into default body.
                        self.seal_with_goto(def_bb, &[]);
                    }
                    default_bb = Some(def_bb);
                    self.switch_to_block(def_bb);
                }
                _ => {
                    if !has_clause {
                        return Err(self.syntax_here("invalid switch statement"));
                    }
                    if head_weight.is_none() {
                        head_weight = Some(self.enter_recursion(ParserStackFrame::StatementHead)?);
                    }
                    self.parse_statement_or_decl(completion, StatementPosition::NestedList)?;
                }
            }
        }
        self.advance()?;
        if let Some(weight) = head_weight {
            self.leave_recursion(weight);
        }

        // Fall through from the final clause body to `break_bb`.
        self.seal_with_goto(break_bb, &[]);
        // Connect the last failed case test to `default_bb` or `break_bb`.
        if !self.is_summary()
            && let Some(no_match_bb) = pending_no_match
        {
            let target = default_bb.unwrap_or(break_bb);
            self.current_ir_mut().hir.blocks[no_match_bb.index()].term = HirTerminator::Goto {
                target,
                args: VRegRange::EMPTY,
            };
        }
        self.switch_to_block(break_bb);
        let _ = self.pop_break_control()?;
        self.finish_control_statement();
        self.pop_scope(scope)?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_try_statement(
        &mut self,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        if matches!(completion, StatementCompletion::Eval) {
            self.set_eval_ret_undefined()?;
        }
        self.advance()?;
        if !self.is_punctuator(Punctuator::LeftBrace) {
            return Err(self.syntax_here("expecting '{'"));
        }

        let outer_region = self.current_region();
        let try_start_block = self.current_ir().hir.blocks.len();
        let catch_bb = self.alloc_block_in(outer_region);
        let exc_val = self.current_ir_mut().hir.add_block_param(catch_bb);
        let try_region = self.current_ir_mut().hir.push_region(
            outer_region,
            HirRegionKind::Catch { handler: catch_bb },
            None,
        );
        let fin_bb = self.alloc_block_in(outer_region);
        let (fin_ret_var, fin_ret_fresh) = self.acquire_ret_var()?;
        let after_bb = self.alloc_block_in(outer_region);

        let try_bb = self.alloc_block_in(try_region);
        self.seal_with_goto(try_bb, &[]);
        self.switch_to_block(try_bb);
        self.push_try_finally_control(outer_region, Some((fin_bb, fin_ret_var)));
        self.parse_block_statement(completion)?;
        let try_control = self.pop_break_control()?;
        if try_control.kind != BreakControlKind::TryFinally {
            return Err(Error::internal("try block lost its finally control"));
        }

        // Normal exit from `try`: leave `try_region`, call `finally`, jump to `after_bb`.
        let try_normal_exit = self.alloc_block_in(outer_region);
        self.seal_with_goto(try_normal_exit, &[]);
        self.switch_to_block(try_normal_exit);
        self.terminate(
            HirTerminator::Gosub {
                target: fin_bb,
                ret_var: fin_ret_var,
                ret_block: after_bb,
            },
            None,
        );

        // Parse `catch` and/or `finally`.
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Catch)) {
            self.advance()?;
            self.switch_to_block(catch_bb);
            let catch_scope = self.push_scope(ScopeKind::Catch);
            // Replace EnterScope(catch_scope) with PrepareCatchScope(catch_scope) so
            // CatchParameter slots start at `undefined` before pattern defaults run.
            if !self.is_summary() {
                let ops = &mut self.current_ir_mut().hir.blocks[catch_bb.index()].ops;
                if let Some(last) = ops.last_mut()
                    && last.op == HirOp::EnterScope(catch_scope)
                {
                    last.op = HirOp::PrepareCatchScope(catch_scope);
                }
            }

            // Exceptions thrown while evaluating catch parameter destructuring or
            // catch body still run `finally` and rethrow.
            let catch2_bb = self.alloc_block_in(outer_region);
            let exc2_val = self.current_ir_mut().hir.add_block_param(catch2_bb);
            let catch_region = self.current_ir_mut().hir.push_region(
                outer_region,
                HirRegionKind::Catch { handler: catch2_bb },
                None,
            );

            if !self.is_punctuator(Punctuator::LeftBrace) {
                self.expect_punctuator(Punctuator::LeftParen)?;
                if self.is_punctuator(Punctuator::LeftBrace) {
                    self.push_val(exc_val);
                    self.parse_catch_object_binding_pattern()?;
                } else if self.is_punctuator(Punctuator::LeftBracket) {
                    self.push_val(exc_val);
                    self.parse_catch_array_binding_pattern()?;
                } else {
                    let token = *self.current();
                    let TokenKind::Identifier(identifier) = token.kind else {
                        return Err(self.syntax_here("identifier expected"));
                    };
                    if identifier.escaped_reserved_word {
                        return Err(self.syntax_here("identifier expected"));
                    }
                    self.validate_identifier_reservation(
                        &identifier,
                        token.span,
                        self.current_ir().strict,
                        IdentifierContext::Variable,
                    )?;
                    let name = self.intern_identifier(&identifier);
                    let invalid_strict_name = self.current_ir().strict
                        && matches!(self.names.name(name), "eval" | "arguments");
                    self.advance()?;
                    if invalid_strict_name {
                        return Err(Error::syntax(
                            "invalid variable name in strict mode",
                            self.current().span,
                        ));
                    }
                    self.register_lexical_binding(
                        name,
                        token.span,
                        self.current().span,
                        false,
                        false,
                    )?;
                    let catch_binding = self
                        .current_ir()
                        .binding_id_in_scope(catch_scope, name)
                        .ok_or_else(|| Error::internal("catch binding was not registered"))?;
                    self.current_ir_mut().bindings[catch_binding.0].is_catch_parameter = true;
                    let scope = self.current_ir().context.current_scope;
                    self.emit_ident_write(
                        name,
                        token.span,
                        scope,
                        IdentAccess::Initialize,
                        exc_val,
                        None,
                    )?;
                }
                self.expect_punctuator(Punctuator::RightParen)?;
            }

            let catch_body_bb = self.alloc_block_in(catch_region);
            self.seal_with_goto(catch_body_bb, &[]);
            self.switch_to_block(catch_body_bb);
            self.expect_punctuator(Punctuator::LeftBrace)?;
            let catch_body_scope = if self.is_punctuator(Punctuator::RightBrace) {
                None
            } else {
                Some(self.push_scope(ScopeKind::Block))
            };
            self.push_try_finally_control(outer_region, Some((fin_bb, fin_ret_var)));
            while !self.is_punctuator(Punctuator::RightBrace) {
                if self.at_eof() {
                    return Err(self.syntax_here("unterminated catch block"));
                }
                self.parse_statement_or_decl(completion, StatementPosition::NestedList)?;
            }
            self.advance()?;
            let catch_control = self.pop_break_control()?;
            if catch_control.kind != BreakControlKind::TryFinally {
                return Err(Error::internal("catch block lost its finally control"));
            }
            if let Some(catch_body_scope) = catch_body_scope {
                self.pop_scope(catch_body_scope)?;
            }
            self.pop_scope(catch_scope)?;

            let catch_normal_exit = self.alloc_block_in(outer_region);
            self.seal_with_goto(catch_normal_exit, &[]);
            self.switch_to_block(catch_normal_exit);
            self.terminate(
                HirTerminator::Gosub {
                    target: fin_bb,
                    ret_var: fin_ret_var,
                    ret_block: after_bb,
                },
                None,
            );

            // Exception escaping catch body: run finally, then rethrow `exc2_val`.
            self.switch_to_block(catch2_bb);
            let rethrow2_bb = self.alloc_block_in(outer_region);
            self.terminate(
                HirTerminator::Gosub {
                    target: fin_bb,
                    ret_var: fin_ret_var,
                    ret_block: rethrow2_bb,
                },
                None,
            );
            self.switch_to_block(rethrow2_bb);
            self.terminate(HirTerminator::Throw(exc2_val), None);
        } else if matches!(self.current().kind, TokenKind::Keyword(Keyword::Finally)) {
            // Try-finally without catch: run finally, then rethrow `exc_val`.
            self.switch_to_block(catch_bb);
            let rethrow_bb = self.alloc_block_in(outer_region);
            self.terminate(
                HirTerminator::Gosub {
                    target: fin_bb,
                    ret_var: fin_ret_var,
                    ret_block: rethrow_bb,
                },
                None,
            );
            self.switch_to_block(rethrow_bb);
            self.terminate(HirTerminator::Throw(exc_val), None);
        } else {
            return Err(self.syntax_here("expecting catch or finally"));
        }

        // Finally body (or empty stub simplified away when no `finally` was authored).
        self.switch_to_block(fin_bb);
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Finally)) {
            self.advance()?;
            self.push_break_control(
                BreakControlKind::FinallyBody,
                None,
                BlockId::NONE,
                BlockId::NONE,
            );

            let saved_eval_ret = if matches!(completion, StatementCompletion::Eval) {
                let eval_ret = self.eval_ret_local()?;
                let function = &mut self.functions[self.current_function];
                let saved = function.add_synthetic_local(
                    SyntheticLocalKind::FinallySavedEvalCompletion,
                    &mut self.names,
                )?;
                let (_, cur_ret) = self.emit_val_op_at(
                    HirOp::GetLocal {
                        local: eval_ret,
                        check: false,
                    },
                    None,
                );
                self.emit_void_at(
                    HirOp::PutLocal {
                        local: saved,
                        val: cur_ret,
                        check: false,
                    },
                    None,
                );
                self.set_eval_ret_undefined()?;
                Some(saved)
            } else {
                None
            };

            if !self.is_punctuator(Punctuator::LeftBrace) {
                return Err(self.syntax_here("expecting '{'"));
            }
            self.parse_block_statement(completion)?;
            if let Some(saved) = saved_eval_ret {
                let (_, restored) = self.emit_val_op_at(
                    HirOp::GetLocal {
                        local: saved,
                        check: false,
                    },
                    None,
                );
                let eval_ret = self.eval_ret_local()?;
                self.emit_void_at(
                    HirOp::PutLocal {
                        local: eval_ret,
                        val: restored,
                        check: false,
                    },
                    None,
                );
            }
            let finally_control = self.pop_break_control()?;
            if finally_control.kind != BreakControlKind::FinallyBody {
                return Err(Error::internal("finally body control is malformed"));
            }
            self.terminate(
                HirTerminator::Ret {
                    ret_var: fin_ret_var,
                },
                None,
            );
            self.release_ret_var(fin_ret_var, true, fin_ret_fresh);
        } else {
            // No `finally` clause: rewrite every `Gosub(fin_bb)` inside THIS try
            // statement (`try_start_block..`) to `Goto(ret_block)` directly so
            // `try..catch` pays zero `Gosub`/`Ret` overhead and stays O(try_size).
            if !self.is_summary() {
                for block in &mut self.current_ir_mut().hir.blocks[try_start_block..] {
                    if let HirTerminator::Gosub {
                        target, ret_block, ..
                    } = block.term
                        && target == fin_bb
                    {
                        block.term = HirTerminator::Goto {
                            target: ret_block,
                            args: VRegRange::EMPTY,
                        };
                    }
                }
            }
            self.terminate(HirTerminator::Unreachable, None);
            self.release_ret_var(fin_ret_var, false, fin_ret_fresh);
        }

        self.switch_to_block(after_bb);
        self.finish_control_statement();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_expression_statement(
        &mut self,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let start_bb = self.current_block();
        let expression_start = self.current_op_len();
        let expression_site = source_offset(self.current().span)?;
        self.parse_expression()?;
        let val = self.pop_val()?;
        // Seed first emitted instruction with statement-entry source marker if unset.
        if !self.is_summary()
            && let Some(first) = self.current_ir_mut().hir.blocks[start_bb.index()]
                .ops
                .get_mut(expression_start)
            && first.site == HirInsn::NO_SITE
        {
            first.site = expression_site.get();
        }
        if matches!(completion, StatementCompletion::Eval) {
            let ret_local = self.eval_ret_local()?;
            self.emit_void_at(
                HirOp::PutLocal {
                    local: ret_local,
                    val,
                    check: false,
                },
                None,
            );
        }
        self.consume_statement_terminator()
    }

    pub(in crate::engine::compiler) fn set_eval_ret_undefined(&mut self) -> Result<(), Error> {
        let ret_local = self.eval_ret_local()?;
        let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
        self.emit_void_at(
            HirOp::PutLocal {
                local: ret_local,
                val: undef,
                check: false,
            },
            None,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_return_statement(&mut self) -> Result<(), Error> {
        if self.current_ir().class_initializer_kind == Some(ClassInitializerKind::StaticBlock) {
            return Err(self.syntax_here("return in a static initializer block"));
        }
        let saved_region = self.current_region();
        let return_span = self.current().span;
        self.advance()?;
        let has_value = !(self.current().line_terminator_before
            || self.at_eof()
            || self.is_punctuator(Punctuator::Semicolon)
            || self.is_punctuator(Punctuator::RightBrace));
        let val = if !has_value {
            self.emit_val_op_at(HirOp::Undefined, None).1
        } else {
            self.parse_expression()?;
            let v = self.pop_val()?;
            // Preserve QuickJS's tail-call source marker on `return f(...)`.
            if !self.is_summary() {
                let bb = self.current_block();
                if let Some(last) = self.current_ir_mut().hir.blocks[bb.index()].ops.last_mut()
                    && last.dst == v
                    && matches!(
                        last.op,
                        HirOp::Call { .. } | HirOp::CallMethod { .. } | HirOp::TemplateCall { .. }
                    )
                {
                    last.site = source_offset(return_span)?.get();
                }
            }
            v
        };
        self.emit_return_completion(val, return_span, has_value)?;
        self.consume_statement_terminator()?;
        let dead = self.alloc_block_in(saved_region);
        self.switch_to_block(dead);
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_throw_statement(&mut self) -> Result<(), Error> {
        let saved_region = self.current_region();
        let throw_span = self.current().span;
        self.advance()?;
        if self.current().line_terminator_before {
            return Err(Error::syntax(
                "line terminator not allowed after throw",
                self.current().span,
            ));
        }
        self.parse_expression()?;
        let val = self.pop_val()?;
        self.terminate(HirTerminator::Throw(val), Some(source_offset(throw_span)?));
        self.consume_statement_terminator()?;
        let dead = self.alloc_block_in(saved_region);
        self.switch_to_block(dead);
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_lexical_statement(&mut self) -> Result<(), Error> {
        self.parse_lexical_declarations_with_in(InMode::Allow)?;
        self.consume_statement_terminator()
    }

    pub(in crate::engine::compiler) fn parse_lexical_declarations_with_in(
        &mut self,
        mode: InMode,
    ) -> Result<(), Error> {
        self.with_in_mode(mode, Self::parse_lexical_declarations)
    }

    pub(in crate::engine::compiler) fn parse_lexical_declarations(&mut self) -> Result<(), Error> {
        let is_const = matches!(self.current().kind, TokenKind::Keyword(Keyword::Const));
        self.advance()?;

        loop {
            if self.is_punctuator(Punctuator::LeftBracket) {
                self.parse_array_binding_declaration(ForAssignmentDeclaration::Lexical, is_const)?;
            } else if self.is_punctuator(Punctuator::LeftBrace) {
                self.parse_object_binding_declaration(ForAssignmentDeclaration::Lexical, is_const)?;
            } else {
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
                if self.identical_name(&identifier, "let") {
                    return Err(Error::syntax(
                        "'let' is not a valid lexical identifier",
                        token.span,
                    ));
                }
                let name = self.intern_identifier(&identifier);
                let strict = self.current_ir().strict;
                self.advance()?;
                if strict && matches!(self.names.name(name), "eval" | "arguments") {
                    return Err(Error::syntax(
                        "invalid variable name in strict mode",
                        self.current().span,
                    ));
                }
                self.register_lexical_binding(
                    name,
                    token.span,
                    self.current().span,
                    is_const,
                    false,
                )?;

                let initializer_span = self.current().span;
                let (val, initializer_site) = if self.consume_punctuator(Punctuator::Equal)? {
                    let site = source_offset(initializer_span)?;
                    self.parse_assignment()?;
                    let v = self.pop_val()?;
                    if let Some(definition) = self.take_anonymous_function_definition() {
                        let name_constant = self.add_constant(HirConstant::Primitive(
                            Value::String(JsString::try_from_utf8(self.names.name(name))?),
                        ))?;
                        self.emit_anonymous_set_name_fixed(definition, v, name_constant)?;
                    }
                    (v, site)
                } else {
                    if is_const {
                        return Err(Error::syntax(
                            "missing initializer for const variable",
                            self.current().span,
                        ));
                    }
                    let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
                    (undef, source_offset(token.span)?)
                };
                let scope = self.current_ir().context.current_scope;
                self.emit_ident_write(
                    name,
                    token.span,
                    scope,
                    IdentAccess::Initialize,
                    val,
                    Some(initializer_site),
                )?;
            }

            if !self.consume_punctuator(Punctuator::Comma)? {
                break;
            }
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_var_statement(&mut self) -> Result<(), Error> {
        self.advance()?;
        self.parse_var_declarations_with_in(InMode::Allow)?;
        self.consume_statement_terminator()
    }

    pub(in crate::engine::compiler) fn parse_var_declarations_with_in(
        &mut self,
        mode: InMode,
    ) -> Result<(), Error> {
        self.with_in_mode(mode, Self::parse_var_declarations)
    }

    pub(in crate::engine::compiler) fn parse_var_declarations(&mut self) -> Result<(), Error> {
        loop {
            if self.is_punctuator(Punctuator::LeftBracket) {
                self.parse_array_binding_declaration(ForAssignmentDeclaration::Var, false)?;
            } else if self.is_punctuator(Punctuator::LeftBrace) {
                self.parse_object_binding_declaration(ForAssignmentDeclaration::Var, false)?;
            } else {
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

                let initializer_span = self.current().span;
                if self.consume_punctuator(Punctuator::Equal)? {
                    let scope = self.current_ir().context.current_scope;
                    self.parse_assignment()?;
                    let val = self.pop_val()?;
                    if let Some(definition) = self.take_anonymous_function_definition() {
                        let name_constant = self.add_constant(HirConstant::Primitive(
                            Value::String(JsString::try_from_utf8(self.names.name(name))?),
                        ))?;
                        self.emit_anonymous_set_name_fixed(definition, val, name_constant)?;
                    }
                    self.emit_ident_write(
                        name,
                        token.span,
                        scope,
                        IdentAccess::Put,
                        val,
                        Some(source_offset(initializer_span)?),
                    )?;
                }
            }

            if !self.consume_punctuator(Punctuator::Comma)? {
                break;
            }
        }
        Ok(())
    }
}
