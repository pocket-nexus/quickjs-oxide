//! Expression precedence, references and assignments emitting Register HIR.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{
    BinaryOp, CmpOp, ExecutionKind, HirConstant, HirInsn, HirOp, HirTerminator, IdentAccess,
    PrivateAccess, SuperPutOp, UnaryOp, VReg, VRegRange,
};
use crate::engine::compiler::lexer::{Keyword, Punctuator, Span, TokenKind};
use crate::engine::compiler::optional_chain::PendingOptionalChain;
use crate::engine::compiler::parser::calls::ParsedCallArgs;
use crate::engine::compiler::parser::context::{
    IdentifierReference, InMode, LogicalAssignment, MemberReference, Parser, PendingMemberRef,
    PowerMode,
};
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::compiler::stack_guard::ParserStackFrame;
use crate::engine::value::{JsString, PrimitiveValue as Value};

#[derive(Clone, Copy)]
enum BinOrCmp {
    Binary(BinaryOp),
    Compare(CmpOp),
}

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn consume_statement_terminator(
        &mut self,
    ) -> Result<(), Error> {
        if self.consume_punctuator(Punctuator::Semicolon)?
            || self.at_eof()
            || self.is_punctuator(Punctuator::RightBrace)
            || self.current().line_terminator_before
        {
            Ok(())
        } else {
            Err(self.syntax_here("expecting ';'"))
        }
    }

    pub(in crate::engine::compiler) fn parse_expression(&mut self) -> Result<(), Error> {
        self.with_in_mode(InMode::Allow, Self::parse_comma)
    }

    pub(in crate::engine::compiler) fn parse_expression_no_in(&mut self) -> Result<(), Error> {
        self.with_in_mode(InMode::Disallow, Self::parse_comma)
    }

    pub(in crate::engine::compiler) fn parse_assignment_allow_in(&mut self) -> Result<(), Error> {
        self.with_in_mode(InMode::Allow, Self::parse_assignment)
    }

    pub(in crate::engine::compiler) fn with_in_mode<T>(
        &mut self,
        mode: InMode,
        parse: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let previous = std::mem::replace(&mut self.in_mode, mode);
        let result = parse(self);
        self.in_mode = previous;
        result
    }

    pub(in crate::engine::compiler) fn parse_comma(&mut self) -> Result<(), Error> {
        self.parse_assignment()?;
        let mut has_comma = false;
        while self.is_punctuator(Punctuator::Comma) {
            self.advance()?;
            has_comma = true;
            let _ = self.pop_val()?;
            self.parse_assignment()?;
        }
        if has_comma {
            self.anonymous_function_definition = None;
            self.clear_tail_refs();
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_assignment(&mut self) -> Result<(), Error> {
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Yield)) {
            return self.parse_recursion(ParserStackFrame::Yield, Self::parse_yield_expression);
        }
        if let Some(head) = self.async_arrow_ahead() {
            return self.parse_async_arrow_function(head);
        }
        if let Some(head) = self.arrow_head_ahead() {
            return self.parse_arrow_function(head);
        }
        let Some(declined) = self.lookahead.get_mut().declined_arrow.take() else {
            return self.parse_assignment_tail();
        };
        let result = self.parse_assignment_tail();
        if (result.is_err() || self.is_punctuator(Punctuator::Arrow))
            && let Some(error) = self.declined_arrow_error(declined)
        {
            return Err(error);
        }
        result
    }

    fn parse_assignment_tail(&mut self) -> Result<(), Error> {
        if self.is_punctuator(Punctuator::LeftBrace) {
            let start = self.current().span.start.byte_offset;
            let context = self.lexer.context();
            let is_pattern = if self.is_single_function()
                && let Some(cached) = self.lookup_pass2_bool_hint(start, context)
            {
                cached
            } else {
                let res = self.object_assignment_pattern_ahead();
                self.record_summary_bool_hint(start, context, res);
                res
            };
            if is_pattern {
                return self.parse_object_assignment_expression();
            }
        } else if self.is_punctuator(Punctuator::LeftBracket) {
            let start = self.current().span.start.byte_offset;
            let context = self.lexer.context();
            let is_pattern = if self.is_single_function()
                && let Some(cached) = self.lookup_pass2_bool_hint(start, context)
            {
                cached
            } else {
                let res = self.array_assignment_pattern_ahead();
                self.record_summary_bool_hint(start, context, res);
                res
            };
            if is_pattern {
                return self.parse_array_assignment_expression();
            }
        }
        let direct_identifier_start = matches!(self.current().kind, TokenKind::Identifier(_))
            .then_some(self.current().span.start.byte_offset);
        self.parse_conditional()?;
        if self.current_ir().context.last_optional_chain.is_some()
            && matches!(
                self.current().kind,
                TokenKind::Punctuator(
                    Punctuator::Equal
                        | Punctuator::PlusAssign
                        | Punctuator::MinusAssign
                        | Punctuator::MultiplyAssign
                        | Punctuator::DivideAssign
                        | Punctuator::RemainderAssign
                        | Punctuator::ExponentAssign
                        | Punctuator::ShiftLeftAssign
                        | Punctuator::ShiftRightAssign
                        | Punctuator::UnsignedShiftRightAssign
                        | Punctuator::BitAndAssign
                        | Punctuator::BitOrAssign
                        | Punctuator::BitXorAssign
                        | Punctuator::LogicalAndAssign
                        | Punctuator::LogicalOrAssign
                        | Punctuator::NullishAssign
                )
            )
        {
            self.advance()?;
            return Err(self.syntax_here("invalid assignment left-hand side"));
        }
        let logical = match self.current().kind {
            TokenKind::Punctuator(Punctuator::LogicalAndAssign) => Some(LogicalAssignment::And),
            TokenKind::Punctuator(Punctuator::LogicalOrAssign) => Some(LogicalAssignment::Or),
            TokenKind::Punctuator(Punctuator::NullishAssign) => Some(LogicalAssignment::Nullish),
            _ => None,
        };
        if let Some(logical) = logical {
            if let Some((target, old_val)) = self.keep_tail_identifier_get()? {
                let infer_name = direct_identifier_start == Some(target.span.start.byte_offset);
                return self
                    .parse_logical_identifier_assignment(target, old_val, logical, infer_name);
            }
            return self.parse_logical_member_assignment(logical);
        }

        let assignment_span = self.current().span;
        let compound = match self.current().kind {
            TokenKind::Punctuator(Punctuator::Equal) => None,
            TokenKind::Punctuator(Punctuator::PlusAssign) => Some(BinaryOp::Add),
            TokenKind::Punctuator(Punctuator::MinusAssign) => Some(BinaryOp::Sub),
            TokenKind::Punctuator(Punctuator::MultiplyAssign) => Some(BinaryOp::Mul),
            TokenKind::Punctuator(Punctuator::DivideAssign) => Some(BinaryOp::Div),
            TokenKind::Punctuator(Punctuator::RemainderAssign) => Some(BinaryOp::Mod),
            TokenKind::Punctuator(Punctuator::ExponentAssign) => Some(BinaryOp::Pow),
            TokenKind::Punctuator(Punctuator::ShiftLeftAssign) => Some(BinaryOp::Shl),
            TokenKind::Punctuator(Punctuator::ShiftRightAssign) => Some(BinaryOp::Sar),
            TokenKind::Punctuator(Punctuator::UnsignedShiftRightAssign) => Some(BinaryOp::Shr),
            TokenKind::Punctuator(Punctuator::BitAndAssign) => Some(BinaryOp::BitAnd),
            TokenKind::Punctuator(Punctuator::BitXorAssign) => Some(BinaryOp::BitXor),
            TokenKind::Punctuator(Punctuator::BitOrAssign) => Some(BinaryOp::BitOr),
            _ => return Ok(()),
        };

        if let Some(op) = compound {
            if let Some((target, old_val)) = self.keep_tail_identifier_get()? {
                self.advance()?;
                self.validate_identifier_assignment_target(&target)?;
                self.add_compat_depth(1);
                self.parse_assignment_rhs()?;
                let rhs = self.pop_val()?;
                self.sub_compat_depth(1);
                let (_, new_val) = self.emit_val_op_at(
                    HirOp::Binary {
                        op,
                        lhs: old_val,
                        rhs,
                    },
                    Some(source_offset(assignment_span)?),
                );
                self.anonymous_function_definition = None;
                self.emit_ident_write(
                    target.name,
                    target.span,
                    target.scope,
                    IdentAccess::Put,
                    new_val,
                    None,
                )?;
                self.push_val(new_val);
                self.clear_tail_refs();
                return Ok(());
            }
            let Some((target, old_val)) = self.promote_tail_member_get_for_compound()? else {
                self.advance()?;
                return Err(self.syntax_here("invalid assignment left-hand side"));
            };
            self.advance()?;
            let pinned = member_reference_compat_depth(&target) + 1;
            self.add_compat_depth(pinned);
            self.parse_assignment_rhs()?;
            let rhs = self.pop_val()?;
            self.sub_compat_depth(pinned);
            let (_, new_val) = self.emit_val_op_at(
                HirOp::Binary {
                    op,
                    lhs: old_val,
                    rhs,
                },
                Some(source_offset(assignment_span)?),
            );
            self.anonymous_function_definition = None;
            self.emit_member_put(target, new_val)?;
            self.push_val(new_val);
            self.clear_tail_refs();
            return Ok(());
        }

        if let Some(target) = self.take_tail_identifier_reference()? {
            self.advance()?;
            self.validate_identifier_assignment_target(&target)?;
            let (_, env) = self.emit_unresolved_ident(
                target.name,
                target.span,
                target.scope,
                IdentAccess::PrepareRef,
                VReg::NONE,
                VReg::NONE,
                Some(source_offset(target.span)?),
            )?;
            let rhs_bb = self.current_block();
            let rhs_start = self.current_op_len();
            self.parse_assignment_rhs()?;
            let rhs = self.pop_val()?;
            if !self.is_summary()
                && let Some(first) = self.current_ir_mut().hir.blocks[rhs_bb.index()]
                    .ops
                    .get_mut(rhs_start)
                && first.site == HirInsn::NO_SITE
            {
                first.site = source_offset(target.span)?.get();
            }
            let anonymous_rhs = self.take_anonymous_function_definition();
            if direct_identifier_start == Some(target.span.start.byte_offset)
                && let Some(definition) = anonymous_rhs
            {
                let name_constant = self.add_constant(HirConstant::Primitive(Value::String(
                    JsString::try_from_utf8(self.names.name(target.name))?,
                )))?;
                self.emit_anonymous_set_name_fixed(definition, rhs, name_constant)?;
            }
            self.emit_unresolved_ident(
                target.name,
                target.span,
                target.scope,
                IdentAccess::PutPreparedRef,
                rhs,
                env,
                None,
            )?;
            self.push_val(rhs);
            self.anonymous_function_definition = None;
            self.clear_tail_refs();
            return Ok(());
        }

        let Some(target) = self.take_tail_member_reference()? else {
            self.advance()?;
            return Err(self.syntax_here("invalid assignment left-hand side"));
        };
        self.advance()?;
        let rhs_bb = self.current_block();
        let rhs_start = self.current_op_len();
        let pinned = member_reference_compat_depth(&target);
        self.add_compat_depth(pinned);
        self.parse_assignment_rhs()?;
        let rhs = self.pop_val()?;
        self.sub_compat_depth(pinned);
        let site = match &target {
            MemberReference::Field { site, .. }
            | MemberReference::Computed { site, .. }
            | MemberReference::Super { site, .. }
            | MemberReference::Private { site, .. } => *site,
        };
        if !self.is_summary()
            && let Some(first) = self.current_ir_mut().hir.blocks[rhs_bb.index()]
                .ops
                .get_mut(rhs_start)
            && first.site == HirInsn::NO_SITE
        {
            first.site = site.get();
        }
        self.anonymous_function_definition = None;
        self.emit_member_put(target, rhs)?;
        self.push_val(rhs);
        self.clear_tail_refs();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_logical_identifier_assignment(
        &mut self,
        target: IdentifierReference,
        old_val: VReg,
        logical: LogicalAssignment,
        infer_name: bool,
    ) -> Result<(), Error> {
        self.advance()?;
        self.validate_identifier_assignment_target(&target)?;
        let assign_bb = self.alloc_block();
        let join_bb = self.alloc_block();
        let join_val = self.current_ir_mut().hir.add_block_param(join_bb);
        let short_args = self.current_ir_mut().hir.push_args(&[old_val]);
        match logical {
            LogicalAssignment::Or => self.terminate(
                HirTerminator::Branch {
                    cond: old_val,
                    then_block: join_bb,
                    then_args: short_args,
                    else_block: assign_bb,
                    else_args: VRegRange::EMPTY,
                },
                None,
            ),
            LogicalAssignment::And => self.terminate(
                HirTerminator::Branch {
                    cond: old_val,
                    then_block: assign_bb,
                    then_args: VRegRange::EMPTY,
                    else_block: join_bb,
                    else_args: short_args,
                },
                None,
            ),
            LogicalAssignment::Nullish => self.terminate(
                HirTerminator::BranchNullish {
                    val: old_val,
                    nullish_block: assign_bb,
                    nullish_args: VRegRange::EMPTY,
                    non_nullish_block: join_bb,
                    non_nullish_args: short_args,
                },
                None,
            ),
        }

        self.switch_to_block(assign_bb);
        self.parse_assignment_rhs()?;
        let rhs = self.pop_val()?;
        let anonymous_rhs = self.take_anonymous_function_definition();
        if infer_name && let Some(definition) = anonymous_rhs {
            let name_constant = self.add_constant(HirConstant::Primitive(Value::String(
                JsString::try_from_utf8(self.names.name(target.name))?,
            )))?;
            self.emit_anonymous_set_name_fixed(definition, rhs, name_constant)?;
        }
        self.emit_ident_write(
            target.name,
            target.span,
            target.scope,
            IdentAccess::Put,
            rhs,
            None,
        )?;
        self.seal_with_goto(join_bb, &[rhs]);

        self.switch_to_block(join_bb);
        self.push_val(join_val);
        self.anonymous_function_definition = None;
        self.clear_tail_refs();
        Ok(())
    }

    pub(in crate::engine::compiler) fn validate_identifier_assignment_target(
        &self,
        target: &IdentifierReference,
    ) -> Result<(), Error> {
        if self.current_ir().strict && matches!(self.names.name(target.name), "eval" | "arguments")
        {
            return Err(self.syntax_here("invalid lvalue in strict mode"));
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_logical_member_assignment(
        &mut self,
        logical: LogicalAssignment,
    ) -> Result<(), Error> {
        let Some((target, old_val)) = self.promote_tail_member_get_for_compound()? else {
            self.advance()?;
            return Err(self.syntax_here("invalid assignment left-hand side"));
        };
        self.advance()?;
        let assign_bb = self.alloc_block();
        let join_bb = self.alloc_block();
        let join_val = self.current_ir_mut().hir.add_block_param(join_bb);
        let short_args = self.current_ir_mut().hir.push_args(&[old_val]);
        match logical {
            LogicalAssignment::Or => self.terminate(
                HirTerminator::Branch {
                    cond: old_val,
                    then_block: join_bb,
                    then_args: short_args,
                    else_block: assign_bb,
                    else_args: VRegRange::EMPTY,
                },
                None,
            ),
            LogicalAssignment::And => self.terminate(
                HirTerminator::Branch {
                    cond: old_val,
                    then_block: assign_bb,
                    then_args: VRegRange::EMPTY,
                    else_block: join_bb,
                    else_args: short_args,
                },
                None,
            ),
            LogicalAssignment::Nullish => self.terminate(
                HirTerminator::BranchNullish {
                    val: old_val,
                    nullish_block: assign_bb,
                    nullish_args: VRegRange::EMPTY,
                    non_nullish_block: join_bb,
                    non_nullish_args: short_args,
                },
                None,
            ),
        }

        self.switch_to_block(assign_bb);
        let pinned = member_reference_compat_depth(&target);
        self.add_compat_depth(pinned);
        self.parse_assignment_rhs()?;
        let rhs = self.pop_val()?;
        self.sub_compat_depth(pinned);
        self.anonymous_function_definition = None;
        self.emit_member_put(target, rhs)?;
        self.seal_with_goto(join_bb, &[rhs]);

        self.switch_to_block(join_bb);
        self.push_val(join_val);
        self.clear_tail_refs();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_conditional(&mut self) -> Result<(), Error> {
        self.parse_coalesce()?;
        if !self.is_punctuator(Punctuator::Question) {
            return Ok(());
        }
        self.advance()?;
        self.anonymous_function_definition = None;
        let cond = self.pop_val()?;

        let then_bb = self.alloc_block();
        let else_bb = self.alloc_block();
        let join_bb = self.alloc_block();
        let join_val = self.current_ir_mut().hir.add_block_param(join_bb);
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

        self.switch_to_block(then_bb);
        self.parse_recursion(
            ParserStackFrame::Conditional,
            Self::parse_assignment_allow_in,
        )?;
        let then_val = self.pop_val()?;
        self.expect_punctuator(Punctuator::Colon)?;
        self.seal_with_goto(join_bb, &[then_val]);

        self.switch_to_block(else_bb);
        self.parse_recursion(ParserStackFrame::Conditional, Self::parse_assignment)?;
        let else_val = self.pop_val()?;
        self.anonymous_function_definition = None;
        self.seal_with_goto(join_bb, &[else_val]);

        self.switch_to_block(join_bb);
        self.push_val(join_val);
        self.clear_tail_refs();
        Ok(())
    }

    fn parse_assignment_rhs(&mut self) -> Result<(), Error> {
        self.parse_recursion(ParserStackFrame::Assignment, Self::parse_assignment)
    }

    pub(in crate::engine::compiler) fn parse_coalesce(&mut self) -> Result<(), Error> {
        self.parse_logical_or()?;
        if !self.is_punctuator(Punctuator::NullishCoalesce) {
            return Ok(());
        }
        let join_bb = self.alloc_block();
        let join_val = self.current_ir_mut().hir.add_block_param(join_bb);
        while self.is_punctuator(Punctuator::NullishCoalesce) {
            self.advance()?;
            let lhs = self.pop_val()?;
            let rhs_bb = self.alloc_block();
            let short_args = self.current_ir_mut().hir.push_args(&[lhs]);
            self.terminate(
                HirTerminator::BranchNullish {
                    val: lhs,
                    nullish_block: rhs_bb,
                    nullish_args: VRegRange::EMPTY,
                    non_nullish_block: join_bb,
                    non_nullish_args: short_args,
                },
                None,
            );
            self.switch_to_block(rhs_bb);
            self.parse_bitwise_or()?;
            self.anonymous_function_definition = None;
        }
        let last = self.pop_val()?;
        self.seal_with_goto(join_bb, &[last]);
        self.switch_to_block(join_bb);
        self.push_val(join_val);
        self.clear_tail_refs();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_logical_or(&mut self) -> Result<(), Error> {
        self.parse_logical_and()?;
        let mut composed = false;
        while self.is_punctuator(Punctuator::LogicalOr) {
            composed = true;
            self.advance()?;
            let lhs = self.pop_val()?;
            let rhs_bb = self.alloc_block();
            let join_bb = self.alloc_block();
            let join_val = self.current_ir_mut().hir.add_block_param(join_bb);
            let short_args = self.current_ir_mut().hir.push_args(&[lhs]);
            self.terminate(
                HirTerminator::Branch {
                    cond: lhs,
                    then_block: join_bb,
                    then_args: short_args,
                    else_block: rhs_bb,
                    else_args: VRegRange::EMPTY,
                },
                None,
            );
            self.switch_to_block(rhs_bb);
            self.parse_logical_and()?;
            let rhs = self.pop_val()?;
            self.seal_with_goto(join_bb, &[rhs]);
            self.switch_to_block(join_bb);
            self.push_val(join_val);
            self.anonymous_function_definition = None;
        }
        if composed && self.is_punctuator(Punctuator::NullishCoalesce) {
            return Err(self.syntax_here("cannot mix ?? with && or ||"));
        }
        if composed {
            self.clear_tail_refs();
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_logical_and(&mut self) -> Result<(), Error> {
        self.parse_bitwise_or()?;
        let mut composed = false;
        while self.is_punctuator(Punctuator::LogicalAnd) {
            composed = true;
            self.advance()?;
            let lhs = self.pop_val()?;
            let rhs_bb = self.alloc_block();
            let join_bb = self.alloc_block();
            let join_val = self.current_ir_mut().hir.add_block_param(join_bb);
            let short_args = self.current_ir_mut().hir.push_args(&[lhs]);
            self.terminate(
                HirTerminator::Branch {
                    cond: lhs,
                    then_block: rhs_bb,
                    then_args: VRegRange::EMPTY,
                    else_block: join_bb,
                    else_args: short_args,
                },
                None,
            );
            self.switch_to_block(rhs_bb);
            self.parse_bitwise_or()?;
            let rhs = self.pop_val()?;
            self.seal_with_goto(join_bb, &[rhs]);
            self.switch_to_block(join_bb);
            self.push_val(join_val);
            self.anonymous_function_definition = None;
        }
        if composed && self.is_punctuator(Punctuator::NullishCoalesce) {
            return Err(self.syntax_here("cannot mix ?? with && or ||"));
        }
        if composed {
            self.clear_tail_refs();
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_bitwise_or(&mut self) -> Result<(), Error> {
        self.parse_binary(1)
    }

    pub(in crate::engine::compiler) fn parse_shift(&mut self) -> Result<(), Error> {
        self.parse_binary(6)
    }

    fn parse_binary(&mut self, minimum: u8) -> Result<(), Error> {
        if minimum > 5 || !self.parse_private_in_head()? {
            self.parse_unary()?;
        }
        while let Some((precedence, operation)) = self.binary_operator() {
            if precedence < minimum {
                break;
            }
            let operation_span = self.current().span;
            self.advance()?;
            self.parse_binary(precedence + 1)?;
            let rhs = self.pop_val()?;
            let lhs = self.pop_val()?;
            let op = match operation {
                BinOrCmp::Binary(op) => HirOp::Binary { op, lhs, rhs },
                BinOrCmp::Compare(op) => HirOp::Compare { op, lhs, rhs },
            };
            self.emit_push_at(op, Some(source_offset(operation_span)?));
            self.clear_tail_refs();
            self.anonymous_function_definition = None;
        }
        Ok(())
    }

    fn binary_operator(&self) -> Option<(u8, BinOrCmp)> {
        use Punctuator::*;
        Some(match self.current().kind {
            TokenKind::Punctuator(operator) => match operator {
                BitOr => (1, BinOrCmp::Binary(BinaryOp::BitOr)),
                BitXor => (2, BinOrCmp::Binary(BinaryOp::BitXor)),
                BitAnd => (3, BinOrCmp::Binary(BinaryOp::BitAnd)),
                EqualEqual => (4, BinOrCmp::Compare(CmpOp::Eq)),
                StrictEqual => (4, BinOrCmp::Compare(CmpOp::StrictEq)),
                NotEqual => (4, BinOrCmp::Compare(CmpOp::Neq)),
                StrictNotEqual => (4, BinOrCmp::Compare(CmpOp::StrictNeq)),
                Less => (5, BinOrCmp::Compare(CmpOp::Lt)),
                LessEqual => (5, BinOrCmp::Compare(CmpOp::Lte)),
                Greater => (5, BinOrCmp::Compare(CmpOp::Gt)),
                GreaterEqual => (5, BinOrCmp::Compare(CmpOp::Gte)),
                ShiftLeft => (6, BinOrCmp::Binary(BinaryOp::Shl)),
                ShiftRight => (6, BinOrCmp::Binary(BinaryOp::Sar)),
                UnsignedShiftRight => (6, BinOrCmp::Binary(BinaryOp::Shr)),
                Plus => (7, BinOrCmp::Binary(BinaryOp::Add)),
                Minus => (7, BinOrCmp::Binary(BinaryOp::Sub)),
                Multiply => (8, BinOrCmp::Binary(BinaryOp::Mul)),
                Divide => (8, BinOrCmp::Binary(BinaryOp::Div)),
                Remainder => (8, BinOrCmp::Binary(BinaryOp::Mod)),
                _ => return None,
            },
            TokenKind::Keyword(Keyword::Instanceof) => (5, BinOrCmp::Binary(BinaryOp::InstanceOf)),
            TokenKind::Keyword(Keyword::In) if self.in_mode == InMode::Allow => {
                (5, BinOrCmp::Binary(BinaryOp::In))
            }
            _ => return None,
        })
    }

    pub(in crate::engine::compiler) fn parse_unary(&mut self) -> Result<(), Error> {
        self.parse_unary_with_power(PowerMode::Allowed)
    }

    fn parse_unary_operand(&mut self) -> Result<(), Error> {
        self.parse_recursion(ParserStackFrame::Unary, |parser| {
            parser.parse_unary_with_power(PowerMode::Forbidden)
        })
    }

    pub(in crate::engine::compiler) fn parse_unary_with_power(
        &mut self,
        power_mode: PowerMode,
    ) -> Result<(), Error> {
        if matches!(
            self.current().kind,
            TokenKind::Punctuator(Punctuator::Increment | Punctuator::Decrement)
        ) {
            let operator_span = self.current().span;
            let increment = self.is_punctuator(Punctuator::Increment);
            self.advance()?;
            self.parse_unary_with_power(PowerMode::None)?;
            self.lower_update_expression(operator_span, increment, false)?;
            return self.parse_power_suffix(power_mode);
        }
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Await)) {
            if !matches!(
                self.current_ir().execution_kind,
                ExecutionKind::Async | ExecutionKind::AsyncGenerator
            ) {
                return Err(self.syntax_here("unexpected 'await' keyword"));
            }
            if !self.current_ir().context.in_function_body {
                return Err(self.syntax_here("await in default expression"));
            }
            self.advance()?;
            self.parse_unary_operand()?;
            let val = self.pop_val()?;
            self.emit_push_at(HirOp::Await(val), None);
            self.anonymous_function_definition = None;
            self.clear_tail_refs();
            return Ok(());
        }
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Typeof)) {
            self.advance()?;
            let start_bb = self.current_block();
            let start_len = self.current_op_len();
            self.parse_unary_operand()?;
            let val = self.pop_val()?;

            // Parentheses preserve an IdentifierReference; rewrite single tail
            // `Get` -> `GetOrUndefined` so `typeof undeclared` does not throw.
            if self.current_block() == start_bb
                && self.current_op_len() == start_len + 1
                && let Some(ident) = self.current_ir().context.last_ident_ref
                && ident.block == start_bb
                && ident.insn_index == start_len
                && ident.result == val
            {
                if self.is_summary() {
                    let f = self.current_ir_mut();
                    if let Some((rb, rlen, ridx)) = f.context.summary_last_ident_ref_idx
                        && rb == start_bb
                        && rlen == start_len
                        && let Some(outline) = f.hir.outline.as_deref_mut()
                        && let Some(crate::engine::compiler::hir::SummaryRef::Ident {
                            access, ..
                        }) = outline.summary_refs.get_mut(ridx)
                        && *access == IdentAccess::Get
                    {
                        *access = IdentAccess::GetOrUndefined;
                    }
                } else if let HirOp::UnresolvedIdent(idx) =
                    self.current_ir().hir.blocks[start_bb.index()].ops[start_len].op
                {
                    let entry = &mut self.current_ir_mut().hir.cold.unresolved_idents[idx as usize];
                    if entry.access == IdentAccess::Get {
                        entry.access = IdentAccess::GetOrUndefined;
                    }
                }
            }
            self.emit_push_at(
                HirOp::Unary {
                    op: UnaryOp::TypeOf,
                    src: val,
                },
                None,
            );
            self.clear_tail_refs();
            self.anonymous_function_definition = None;
            return self.parse_power_suffix(power_mode);
        }
        if matches!(self.current().kind, TokenKind::Keyword(Keyword::Delete)) {
            self.advance()?;
            let start_bb = self.current_block();
            let start_len = self.current_op_len();
            self.parse_unary_operand()?;

            // Optional chain delete: `delete o?.m` / `delete o?.[k]`
            if let Some(chain) = self.current_ir().context.last_optional_chain.clone()
                && self.rewrite_optional_chain_delete(chain)?
            {
                self.anonymous_function_definition = None;
                return self.parse_power_suffix(power_mode);
            }

            if let Some(target) = self.take_tail_member_reference()? {
                match target {
                    MemberReference::Field { obj, key, site } => {
                        self.emit_push_at(HirOp::DeleteField { obj, name: key }, Some(site));
                    }
                    MemberReference::Computed { obj, key, site } => {
                        self.emit_push_at(HirOp::DeleteElem { obj, key }, Some(site));
                    }
                    MemberReference::Super { site, .. } => {
                        self.emit_push_at(HirOp::ThrowDeleteSuper, Some(site));
                    }
                    MemberReference::Private { .. } => {
                        return Err(self.syntax_here("cannot delete a private class field"));
                    }
                }
            } else if self.current_block() == start_bb
                && self.current_op_len() == start_len + 1
                && let Some(ident) = self.current_ir().context.last_ident_ref
                && ident.block == start_bb
                && ident.insn_index == start_len
            {
                if self.current_ir().strict {
                    return Err(self.syntax_here("cannot delete a direct reference in strict mode"));
                }
                if self.is_summary() {
                    let f = self.current_ir_mut();
                    if let Some((rb, rlen, ridx)) = f.context.summary_last_ident_ref_idx
                        && rb == start_bb
                        && rlen == start_len
                        && let Some(outline) = f.hir.outline.as_deref_mut()
                        && let Some(crate::engine::compiler::hir::SummaryRef::Ident {
                            access, ..
                        }) = outline.summary_refs.get_mut(ridx)
                    {
                        *access = IdentAccess::Delete;
                    }
                    f.context.last_ident_ref = None;
                } else if let HirOp::UnresolvedIdent(idx) =
                    self.current_ir().hir.blocks[start_bb.index()].ops[start_len].op
                {
                    self.current_ir_mut().hir.cold.unresolved_idents[idx as usize].access =
                        IdentAccess::Delete;
                    self.current_ir_mut().context.last_ident_ref = None;
                } else {
                    let _ = self.pop_val()?;
                    self.emit_bool(true);
                }
            } else {
                let _ = self.pop_val()?;
                self.emit_bool(true);
            }
            self.clear_tail_refs();
            self.anonymous_function_definition = None;
            return self.parse_power_suffix(power_mode);
        }
        let operation_span = self.current().span;
        let operation = match self.current().kind {
            TokenKind::Punctuator(Punctuator::Plus) => Some((UnaryOp::Plus, true)),
            TokenKind::Punctuator(Punctuator::Minus) => Some((UnaryOp::Neg, true)),
            TokenKind::Punctuator(Punctuator::BitNot) => Some((UnaryOp::BitNot, true)),
            TokenKind::Punctuator(Punctuator::Not) => Some((UnaryOp::Not, false)),
            TokenKind::Keyword(Keyword::Void) => {
                self.advance()?;
                self.parse_unary_operand()?;
                let _ = self.pop_val()?;
                self.emit_undef();
                self.clear_tail_refs();
                self.anonymous_function_definition = None;
                return self.parse_power_suffix(power_mode);
            }
            _ => None,
        };
        if let Some((op, has_site)) = operation {
            self.advance()?;
            self.parse_unary_operand()?;
            let src = self.pop_val()?;
            let site = if has_site {
                Some(source_offset(operation_span)?)
            } else {
                None
            };
            self.emit_push_at(HirOp::Unary { op, src }, site);
            self.clear_tail_refs();
            self.anonymous_function_definition = None;
            return self.parse_power_suffix(power_mode);
        }
        self.parse_postfix()?;
        self.parse_power_suffix(power_mode)
    }

    pub(in crate::engine::compiler) fn parse_power_suffix(
        &mut self,
        power_mode: PowerMode,
    ) -> Result<(), Error> {
        if !self.is_punctuator(Punctuator::Exponent) {
            return Ok(());
        }
        match power_mode {
            PowerMode::None => return Ok(()),
            PowerMode::Forbidden => {
                return Err(Error::new(
                    ErrorKind::Syntax,
                    "unparenthesized unary expression can't appear on the left-hand side of '**'",
                ));
            }
            PowerMode::Allowed => {}
        }

        let operation_span = self.current().span;
        self.advance()?;
        self.parse_recursion(ParserStackFrame::Exponentiation, |parser| {
            parser.parse_unary_with_power(PowerMode::Allowed)
        })?;
        let rhs = self.pop_val()?;
        let lhs = self.pop_val()?;
        self.emit_push_at(
            HirOp::Binary {
                op: BinaryOp::Pow,
                lhs,
                rhs,
            },
            Some(source_offset(operation_span)?),
        );
        self.clear_tail_refs();
        self.anonymous_function_definition = None;
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_postfix(&mut self) -> Result<(), Error> {
        self.parse_left_hand_side_expression()?;
        if !self.current().line_terminator_before
            && matches!(
                self.current().kind,
                TokenKind::Punctuator(Punctuator::Increment | Punctuator::Decrement)
            )
        {
            let operator_span = self.current().span;
            let increment = self.is_punctuator(Punctuator::Increment);
            self.lower_update_expression(operator_span, increment, true)?;
            self.advance()?;
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_left_hand_side_expression(
        &mut self,
    ) -> Result<(), Error> {
        self.parse_primary(true)?;
        let mut optional_chain: Option<PendingOptionalChain> = None;
        loop {
            let optional_call = if self.is_punctuator(Punctuator::OptionalChain) {
                let optional_span = self.current().span;
                self.advance()?;
                let chain = optional_chain.get_or_insert_default();
                if !self.is_punctuator(Punctuator::LeftParen) {
                    let base = self.peek_val()?;
                    self.emit_optional_chain_test(chain, base)?;
                    self.parse_optional_member_suffix(optional_span)?;
                    continue;
                }
                true
            } else {
                false
            };

            if self.parse_member_suffix()? {
                continue;
            }

            if optional_call || self.is_punctuator(Punctuator::LeftParen) {
                let call_span = self.current().span;
                let method_target = self.take_tail_method_call_target()?;
                let direct_eval = if method_target.is_some() || optional_call {
                    false
                } else {
                    self.is_tail_direct_eval()
                };
                let (recv, callee) = match method_target {
                    Some((r, c)) => (Some(r), c),
                    None => (None, self.pop_val()?),
                };
                self.clear_tail_refs();
                if optional_call {
                    self.emit_optional_chain_test(
                        optional_chain
                            .as_mut()
                            .ok_or_else(|| Error::internal("optional call lost its chain"))?,
                        callee,
                    )?;
                }
                self.advance()?;
                let pinned = if recv.is_some() { 2 } else { 1 };
                self.add_compat_depth(pinned);
                let prefix = (!direct_eval && recv.is_some()).then_some(callee);
                let arguments = self.parse_call_arguments_with_prefix(prefix)?;
                let site = Some(source_offset(call_span)?);
                if direct_eval {
                    match arguments {
                        ParsedCallArgs::Fixed { start, arg_count } => {
                            self.record_compat_extra(arg_count);
                            self.sub_compat_depth(pinned);
                            let range = self.finish_fixed_call_args(start);
                            self.emit_push_at(
                                HirOp::EvalCall {
                                    callee,
                                    args: range,
                                },
                                site,
                            );
                        }
                        ParsedCallArgs::Spread(args_arr) => {
                            self.record_compat_extra(2);
                            self.sub_compat_depth(pinned);
                            self.emit_push_at(HirOp::EvalCallSpread { callee, args_arr }, site);
                        }
                    }
                } else {
                    match (recv, arguments) {
                        (Some(recv), ParsedCallArgs::Fixed { start, arg_count }) => {
                            self.record_compat_extra(arg_count);
                            self.sub_compat_depth(pinned);
                            let range = self.finish_fixed_call_args(start);
                            self.emit_push_at(HirOp::CallMethod { recv, args: range }, site);
                        }
                        (None, ParsedCallArgs::Fixed { start, arg_count }) => {
                            self.record_compat_extra(arg_count);
                            self.sub_compat_depth(pinned);
                            let range = self.finish_fixed_call_args(start);
                            self.emit_push_at(
                                HirOp::Call {
                                    callee,
                                    args: range,
                                },
                                site,
                            );
                        }
                        (Some(recv), ParsedCallArgs::Spread(args_arr)) => {
                            self.record_compat_extra(1);
                            self.sub_compat_depth(pinned);
                            self.emit_push_at(
                                HirOp::CallSpread {
                                    callee,
                                    recv,
                                    args_arr,
                                },
                                site,
                            );
                        }
                        (None, ParsedCallArgs::Spread(args_arr)) => {
                            self.record_compat_extra(2);
                            self.sub_compat_depth(pinned);
                            let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
                            self.emit_push_at(
                                HirOp::CallSpread {
                                    callee,
                                    recv: undef,
                                    args_arr,
                                },
                                site,
                            );
                        }
                    }
                }
                self.anonymous_function_definition = None;
                continue;
            }
            if optional_chain.is_some() && matches!(self.current().kind, TokenKind::Template(_)) {
                return Err(self.syntax_here("template literal cannot appear in an optional chain"));
            }
            if self.parse_tagged_template_suffix()? {
                continue;
            }
            break;
        }
        if let Some(optional_chain) = optional_chain {
            self.finish_optional_chain(optional_chain)?;
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn lower_update_expression(
        &mut self,
        operator_span: Span,
        increment: bool,
        postfix: bool,
    ) -> Result<(), Error> {
        if self.current_ir().context.last_optional_chain.is_some() {
            return Err(self.syntax_here("invalid increment/decrement operand"));
        }
        let op = if increment {
            UnaryOp::Inc
        } else {
            UnaryOp::Dec
        };
        let site = Some(source_offset(operator_span)?);

        if let Some((target, cur_val)) = self.keep_tail_identifier_get()? {
            self.validate_identifier_assignment_target(&target)?;
            let (new_val, result_val) = if postfix {
                let (_, old_num) = self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::ToNumeric,
                        src: cur_val,
                    },
                    site,
                );
                let (_, next) = self.emit_val_op_at(HirOp::Unary { op, src: old_num }, site);
                (next, old_num)
            } else {
                let (_, next) = self.emit_val_op_at(HirOp::Unary { op, src: cur_val }, site);
                (next, next)
            };
            self.emit_ident_write(
                target.name,
                target.span,
                target.scope,
                IdentAccess::Put,
                new_val,
                None,
            )?;
            self.push_val(result_val);
            self.clear_tail_refs();
            self.anonymous_function_definition = None;
            return Ok(());
        }

        let Some((target, cur_val)) = self.promote_tail_member_get_for_compound()? else {
            return Err(self.syntax_here("invalid increment/decrement operand"));
        };
        let (new_val, result_val) = if postfix {
            let (_, old_num) = self.emit_val_op_at(
                HirOp::Unary {
                    op: UnaryOp::ToNumeric,
                    src: cur_val,
                },
                site,
            );
            let (_, next) = self.emit_val_op_at(HirOp::Unary { op, src: old_num }, site);
            (next, old_num)
        } else {
            let (_, next) = self.emit_val_op_at(HirOp::Unary { op, src: cur_val }, site);
            (next, next)
        };
        self.anonymous_function_definition = None;
        self.emit_member_put(target, new_val)?;
        self.push_val(result_val);
        self.clear_tail_refs();
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_member_suffix(&mut self) -> Result<bool, Error> {
        if self.is_punctuator(Punctuator::Dot) {
            let member_span = self.current().span;
            self.advance()?;
            let token = *self.current();
            let obj = self.pop_val()?;
            let site = source_offset(member_span)?;
            let key = match token.kind {
                TokenKind::PrivateIdentifier(identifier) => {
                    let name = self.intern_private_identifier(&identifier);
                    self.advance()?;
                    let scope = self.current_ir().context.current_scope;
                    let bb = self.current_block();
                    let (insn_index, result) =
                        self.emit_private_field_get(obj, name, token.span, site)?;
                    self.push_val(result);
                    self.set_last_member_ref(PendingMemberRef {
                        block: bb,
                        insn_index,
                        result,
                        kind: MemberReference::Private {
                            obj,
                            name,
                            span: token.span,
                            scope,
                            site,
                        },
                    });
                    self.current_ir_mut().context.last_ident_ref = None;
                    self.current_ir_mut().context.last_optional_chain = None;
                    self.anonymous_function_definition = None;
                    return Ok(true);
                }
                TokenKind::Identifier(_) | TokenKind::Keyword(_) if self.is_summary() => {
                    self.advance()?;
                    self.reserve_summary_constant()?
                }
                TokenKind::Identifier(identifier) => {
                    let name = self.intern_identifier(&identifier);
                    self.advance()?;
                    let value = self.names.js_string(name)?;
                    self.add_constant(HirConstant::Primitive(Value::String(value)))?
                }
                TokenKind::Keyword(keyword) => {
                    let name = self.intern_name(keyword.as_str());
                    self.advance()?;
                    let value = self.names.js_string(name)?;
                    self.add_constant(HirConstant::Primitive(Value::String(value)))?
                }
                _ => return Err(self.syntax_here("expecting field name")),
            };
            let bb = self.current_block();
            let (insn_index, result) =
                self.emit_push_at(HirOp::GetField { obj, name: key }, Some(site));
            self.set_last_member_ref(PendingMemberRef {
                block: bb,
                insn_index,
                result,
                kind: MemberReference::Field { obj, key, site },
            });
            self.current_ir_mut().context.last_ident_ref = None;
            self.current_ir_mut().context.last_optional_chain = None;
            self.anonymous_function_definition = None;
            return Ok(true);
        }

        if self.is_punctuator(Punctuator::LeftBracket) {
            let member_span = self.current().span;
            let obj = self.pop_val()?;
            self.advance()?;
            self.add_compat_depth(1);
            self.parse_recursion(ParserStackFrame::MemberAccess, Self::parse_expression)?;
            let key = self.pop_val()?;
            self.sub_compat_depth(1);
            self.expect_punctuator(Punctuator::RightBracket)?;
            let site = source_offset(member_span)?;
            let bb = self.current_block();
            let (insn_index, result) = self.emit_push_at(HirOp::GetElem { obj, key }, Some(site));
            self.set_last_member_ref(PendingMemberRef {
                block: bb,
                insn_index,
                result,
                kind: MemberReference::Computed { obj, key, site },
            });
            self.current_ir_mut().context.last_ident_ref = None;
            self.current_ir_mut().context.last_optional_chain = None;
            self.anonymous_function_definition = None;
            return Ok(true);
        }
        Ok(false)
    }

    /// If the expression on top of `expr_stack` is a member read (or a grouped
    /// optional-chain ending in a public member read), pop it and return
    /// `(receiver, callee)` for a method call or tagged template.
    pub(in crate::engine::compiler) fn take_tail_method_call_target(
        &mut self,
    ) -> Result<Option<(VReg, VReg)>, Error> {
        if let Some(pair) = self.promote_optional_chain_for_call()? {
            return Ok(Some(pair));
        }
        let Some(member) = self.current_ir().context.last_member_ref else {
            return Ok(None);
        };
        let bb = self.current_block();
        let len = self.current_op_len();
        let top = self.peek_val()?;
        if member.block != bb || member.insn_index + 1 != len || member.result != top {
            return Ok(None);
        }
        self.current_ir_mut().context.last_member_ref = None;
        let callee = self.pop_val()?;
        let recv = match member.kind {
            MemberReference::Field { obj, .. }
            | MemberReference::Computed { obj, .. }
            | MemberReference::Private { obj, .. } => obj,
            MemberReference::Super { recv, .. } => recv,
        };
        Ok(Some((recv, callee)))
    }

    fn is_tail_direct_eval(&self) -> bool {
        let Some(ident) = self.current_ir().context.last_ident_ref else {
            return false;
        };
        let bb = self.current_block();
        let len = self.current_op_len();
        let top = self.current_ir().context.expr_stack.last().copied();
        ident.block == bb
            && ident.insn_index + 1 == len
            && top == Some(ident.result)
            && self.names.name(ident.name) == "eval"
    }

    /// Keep the tail identifier `Get` instruction in place (for compound
    /// assignment / logical assignment / `++` / `--`), pop its value from
    /// `expr_stack`, and return `(target, current_val)`.
    pub(in crate::engine::compiler) fn keep_tail_identifier_get(
        &mut self,
    ) -> Result<Option<(IdentifierReference, VReg)>, Error> {
        let Some(ident) = self.current_ir().context.last_ident_ref else {
            return Ok(None);
        };
        let bb = self.current_block();
        let len = self.current_op_len();
        let top = self.peek_val()?;
        if ident.block != bb || ident.insn_index + 1 != len || ident.result != top {
            return Ok(None);
        }
        self.current_ir_mut().context.last_ident_ref = None;
        let val = self.pop_val()?;
        Ok(Some((
            IdentifierReference {
                name: ident.name,
                span: ident.span,
                scope: ident.scope,
            },
            val,
        )))
    }

    /// Remove the tail identifier `Get` instruction (for simple `x = rhs` or
    /// `for (x of ...)`), pop its value from `expr_stack`, and return `target`.
    pub(in crate::engine::compiler) fn take_tail_identifier_reference(
        &mut self,
    ) -> Result<Option<IdentifierReference>, Error> {
        let Some(ident) = self.current_ir().context.last_ident_ref else {
            return Ok(None);
        };
        let bb = self.current_block();
        let len = self.current_op_len();
        let top = self.peek_val()?;
        if ident.block != bb || ident.insn_index + 1 != len || ident.result != top {
            return Ok(None);
        }
        self.current_ir_mut().context.last_ident_ref = None;
        let _ = self.pop_val()?;
        if self.is_summary() {
            let f = self.current_ir_mut();
            f.context.summary_op_len = f.context.summary_op_len.saturating_sub(1);
            if let Some((rb, rlen, ridx)) = f.context.summary_last_ident_ref_idx.take()
                && rb == bb
                && rlen == ident.insn_index
                && let Some(outline) = f.hir.outline.as_deref_mut()
                && ridx + 1 == outline.summary_refs.len()
            {
                outline.summary_refs.pop();
            }
        } else {
            self.current_ir_mut().hir.blocks[bb.index()].ops.pop();
        }
        Ok(Some(IdentifierReference {
            name: ident.name,
            span: ident.span,
            scope: ident.scope,
        }))
    }

    /// Remove the tail member `Get` instruction (for `o.p = rhs`, `delete o.p`,
    /// `for (o.p of ...)`), pop its value from `expr_stack`, and return `target`.
    pub(in crate::engine::compiler) fn take_tail_member_reference(
        &mut self,
    ) -> Result<Option<MemberReference>, Error> {
        let Some(member) = self.current_ir().context.last_member_ref else {
            return Ok(None);
        };
        let bb = self.current_block();
        let len = self.current_op_len();
        let top = self.peek_val()?;
        if member.block != bb || member.insn_index + 1 != len || member.result != top {
            return Ok(None);
        }
        self.current_ir_mut().context.last_member_ref = None;
        let _ = self.pop_val()?;
        if self.is_summary() {
            let f = self.current_ir_mut();
            f.context.summary_op_len = f.context.summary_op_len.saturating_sub(1);
        } else {
            self.current_ir_mut().hir.blocks[bb.index()].ops.pop();
        }
        Ok(Some(member.kind))
    }

    /// Prepare a tail member `Get` for compound/logical assignment or `++`/`--`.
    /// For computed keys (`o[k] += v`) and `super[k] += v`, canonicalizes the
    /// key ONCE before reading the old value so `ToPropertyKey` is not repeated!
    pub(in crate::engine::compiler) fn promote_tail_member_get_for_compound(
        &mut self,
    ) -> Result<Option<(MemberReference, VReg)>, Error> {
        let Some(member) = self.current_ir().context.last_member_ref else {
            return Ok(None);
        };
        let bb = self.current_block();
        let len = self.current_op_len();
        let top = self.peek_val()?;
        if member.block != bb || member.insn_index + 1 != len || member.result != top {
            return Ok(None);
        }
        self.current_ir_mut().context.last_member_ref = None;
        let old_val = self.pop_val()?;
        if self.is_summary() {
            return Ok(Some((member.kind, old_val)));
        }
        match member.kind {
            MemberReference::Field { .. } | MemberReference::Private { .. } => {
                Ok(Some((member.kind, old_val)))
            }
            MemberReference::Computed { obj, key, site } => {
                // Replace `GetElem { obj, key }` with:
                //   `canon_key = ToPropertyKeyOf { obj, raw: key }`
                //   `old_val   = GetElem { obj, key: canon_key }`
                self.current_ir_mut().hir.blocks[bb.index()].ops.pop();
                let (_, canon_key) =
                    self.emit_val_op_at(HirOp::ToPropertyKeyOf { obj, raw: key }, None);
                self.current_ir_mut().hir.blocks[bb.index()]
                    .ops
                    .push(HirInsn::new(
                        old_val,
                        Some(site),
                        HirOp::GetElem {
                            obj,
                            key: canon_key,
                        },
                    ));
                Ok(Some((
                    MemberReference::Computed {
                        obj,
                        key: canon_key,
                        site,
                    },
                    old_val,
                )))
            }
            MemberReference::Super {
                recv,
                base,
                key,
                site,
            } => {
                // Replace `GetSuperValue` with:
                //   `canon_key = ToPropKey(key)`
                //   `old_val   = GetSuperValue { recv, base, key: canon_key }`
                self.current_ir_mut().hir.blocks[bb.index()].ops.pop();
                let (_, canon_key) = self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::ToPropKey,
                        src: key,
                    },
                    None,
                );
                self.current_ir_mut().hir.blocks[bb.index()]
                    .ops
                    .push(HirInsn::new(
                        old_val,
                        Some(site),
                        HirOp::GetSuperValue {
                            recv,
                            base,
                            key: canon_key,
                        },
                    ));
                Ok(Some((
                    MemberReference::Super {
                        recv,
                        base,
                        key: canon_key,
                        site,
                    },
                    old_val,
                )))
            }
        }
    }

    pub(in crate::engine::compiler) fn emit_member_put(
        &mut self,
        target: MemberReference,
        val: VReg,
    ) -> Result<(), Error> {
        match target {
            MemberReference::Field { obj, key, .. } => {
                self.emit_void_at(
                    HirOp::PutField {
                        obj,
                        name: key,
                        val,
                    },
                    None,
                );
            }
            MemberReference::Computed { obj, key, .. } => {
                self.emit_void_at(HirOp::PutElem { obj, key, val }, None);
            }
            MemberReference::Super {
                recv, base, key, ..
            } => {
                if self.is_summary() {
                    self.emit_void_at(HirOp::PutSuperValue(0), None);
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
                    self.emit_void_at(HirOp::PutSuperValue(idx), None);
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

fn member_reference_compat_depth(target: &MemberReference) -> usize {
    match target {
        MemberReference::Field { .. } | MemberReference::Private { .. } => 1,
        MemberReference::Computed { .. } => 2,
        MemberReference::Super { .. } => 3,
    }
}
