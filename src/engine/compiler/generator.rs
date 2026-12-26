//! Generator and async-generator suspension lowering into Register HIR.

use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    BlockId, CmpOp, ExecutionKind, HirConstant, HirInsn, HirOp, HirTerminator, VReg, VRegRange,
};
use crate::engine::compiler::lexer::{Keyword, Punctuator, Span, TokenKind};
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::value::{JsString, PrimitiveValue as Value};

impl<'source> Parser<'source> {
    /// Insert `InitialYield` immediately before the authored body scope entry.
    pub(super) fn insert_generator_initial_yield(&mut self) -> Result<(), Error> {
        let function = self.current_ir();
        if !matches!(
            function.execution_kind,
            ExecutionKind::Generator | ExecutionKind::AsyncGenerator
        ) || function.context.in_function_body
        {
            return Err(Error::internal(
                "generator initial yield was inserted in an invalid phase",
            ));
        }
        if self.is_summary() {
            return Ok(());
        }
        let body_scope = function.body_scope;
        let mut found = None;
        for (bi, block) in function.hir.blocks.iter().enumerate() {
            for (ii, insn) in block.ops.iter().enumerate() {
                if insn.op == HirOp::InitialYield {
                    return Err(Error::internal(
                        "generator contains more than one initial yield",
                    ));
                }
                if insn.op == HirOp::EnterScope(body_scope) {
                    found = Some((BlockId(bi as u32), ii));
                }
            }
        }
        let Some((bb, idx)) = found else {
            return Err(Error::internal("generator body has no scope entry"));
        };
        self.current_ir_mut().hir.blocks[bb.index()]
            .ops
            .insert(idx, HirInsn::new(VReg::NONE, None, HirOp::InitialYield));
        Ok(())
    }

    pub(super) fn parse_yield_expression(&mut self) -> Result<(), Error> {
        let yield_span = self.current().span;
        if !matches!(self.current().kind, TokenKind::Keyword(Keyword::Yield)) {
            return Err(Error::internal("yield parser did not start at yield"));
        }
        if !matches!(
            self.current_ir().execution_kind,
            ExecutionKind::Generator | ExecutionKind::AsyncGenerator
        ) {
            return Err(self.syntax_here("unexpected 'yield' keyword"));
        }
        if !self.current_ir().context.in_function_body {
            return Err(self.syntax_here("yield in default expression"));
        }

        self.advance()?;
        let line_terminator = self.current().line_terminator_before;
        let delegated = !line_terminator && self.is_punctuator(Punctuator::Multiply);
        let operand = if delegated {
            self.advance_expression_start()?;
            self.parse_assignment()?;
            self.pop_val()?
        } else if line_terminator || Self::yield_has_no_operand(&self.current().kind) {
            self.emit_val_op_at(HirOp::Undefined, None).1
        } else {
            self.parse_assignment()?;
            self.pop_val()?
        };
        self.anonymous_function_definition = None;

        if delegated {
            let asynchronous = self.current_ir().execution_kind == ExecutionKind::AsyncGenerator;
            let result = self.lower_yield_star(operand, yield_span, asynchronous)?;
            self.push_val(result);
            self.anonymous_function_definition = None;
            self.clear_tail_refs();
            return Ok(());
        }

        let yield_site = source_offset(yield_span)?;
        let yielded = if self.current_ir().execution_kind == ExecutionKind::AsyncGenerator {
            self.emit_val_op_at(HirOp::Await(operand), Some(yield_site))
                .1
        } else {
            operand
        };
        let kind_dst = self.current_ir_mut().hir.fresh_vreg();
        let (_, sent_val) = self.emit_val_op_at(
            HirOp::Yield {
                val: yielded,
                kind_dst,
            },
            Some(yield_site),
        );

        // kind == 0 -> next (continue with `sent_val`), kind != 0 -> return(sent_val).
        let return_bb = self.alloc_block();
        let next_bb = self.alloc_block();
        self.terminate(
            HirTerminator::Branch {
                cond: kind_dst,
                then_block: return_bb,
                then_args: VRegRange::EMPTY,
                else_block: next_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );
        self.switch_to_block(return_bb);
        self.emit_return_completion(sent_val, yield_span, true)?;

        self.switch_to_block(next_bb);
        self.push_val(sent_val);
        self.clear_tail_refs();
        Ok(())
    }

    fn lower_yield_star(
        &mut self,
        iterable: VReg,
        yield_span: Span,
        asynchronous: bool,
    ) -> Result<VReg, Error> {
        let yield_offset = source_offset(yield_span)?;
        let done_key = self.add_constant(HirConstant::Primitive(Value::String(
            JsString::from_static("done"),
        )))?;
        let value_key = self.add_constant(HirConstant::Primitive(Value::String(
            JsString::from_static("value"),
        )))?;

        let iter = self.acquire_iter_var()?;
        if asynchronous {
            self.emit_void_at(HirOp::IterStartAsync { iter, iterable }, None);
        } else {
            self.emit_void_at(
                HirOp::IterStart {
                    iter,
                    iterable,
                    generic: true,
                },
                None,
            );
        }
        let (_, init_arg) = self.emit_val_op_at(HirOp::Undefined, None);

        let loop_bb = self.alloc_block();
        let loop_arg = self.current_ir_mut().hir.add_block_param(loop_bb);
        let yield_bb = self.alloc_block();
        let yield_iter_res = self.current_ir_mut().hir.add_block_param(yield_bb);
        let end_bb = self.alloc_block();
        let end_iter_res = self.current_ir_mut().hir.add_block_param(end_bb);

        self.seal_with_goto(loop_bb, &[init_arg]);

        // loop_bb: call delegate.next(loop_arg)
        self.switch_to_block(loop_bb);
        let (_, mut next_res) = self.emit_val_op_at(
            HirOp::IterCallNext {
                iter,
                arg: loop_arg,
            },
            None,
        );
        if asynchronous {
            next_res = self
                .emit_val_op_at(HirOp::Await(next_res), Some(yield_offset))
                .1;
        }
        self.emit_void_at(HirOp::IterCheckObject(next_res), None);
        let (_, next_done) = self.emit_val_op_at(
            HirOp::GetField {
                obj: next_res,
                name: done_key,
            },
            None,
        );
        let done_args = self.current_ir_mut().hir.push_args(&[next_res]);
        let y_args = self.current_ir_mut().hir.push_args(&[next_res]);
        self.terminate(
            HirTerminator::Branch {
                cond: next_done,
                then_block: end_bb,
                then_args: done_args,
                else_block: yield_bb,
                else_args: y_args,
            },
            None,
        );

        // yield_bb: suspend via YieldStar
        self.switch_to_block(yield_bb);
        let to_yield = if asynchronous {
            self.emit_val_op_at(
                HirOp::GetField {
                    obj: yield_iter_res,
                    name: value_key,
                },
                None,
            )
            .1
        } else {
            yield_iter_res
        };
        let resume_kind = self.current_ir_mut().hir.fresh_vreg();
        let (_, resume_val) = self.emit_val_op_at(
            HirOp::YieldStar {
                val: to_yield,
                kind_dst: resume_kind,
            },
            Some(yield_offset),
        );
        let special_bb = self.alloc_block();
        let loop_back_args = self.current_ir_mut().hir.push_args(&[resume_val]);
        self.terminate(
            HirTerminator::Branch {
                cond: resume_kind,
                then_block: special_bb,
                then_args: VRegRange::EMPTY,
                else_block: loop_bb,
                else_args: loop_back_args,
            },
            None,
        );

        // special_bb: distinguish return (1) vs throw (2)
        self.switch_to_block(special_bb);
        let (_, two) = self.emit_val_op_at(HirOp::ConstInt(2), None);
        let (_, is_throw) = self.emit_val_op_at(
            HirOp::Compare {
                op: CmpOp::StrictEq,
                lhs: resume_kind,
                rhs: two,
            },
            None,
        );
        let throw_bb = self.alloc_block();
        let ret_bb = self.alloc_block();
        self.terminate(
            HirTerminator::Branch {
                cond: is_throw,
                then_block: throw_bb,
                then_args: VRegRange::EMPTY,
                else_block: ret_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        // ret_bb: `.return(resume_val)`
        self.switch_to_block(ret_bb);
        let ret_arg = if asynchronous {
            self.emit_val_op_at(HirOp::Await(resume_val), Some(yield_offset))
                .1
        } else {
            resume_val
        };
        let ret_missing = self.current_ir_mut().hir.fresh_vreg();
        let (_, ret_call_res) = self.emit_val_op_at(
            HirOp::IterCallReturn {
                iter,
                arg: ret_arg,
                missing_dst: ret_missing,
            },
            None,
        );
        let ret_finish_bb = self.alloc_block();
        let ret_finish_val = self.current_ir_mut().hir.add_block_param(ret_finish_bb);
        let ret_present_bb = self.alloc_block();
        let missing_args = self.current_ir_mut().hir.push_args(&[ret_call_res]);
        self.terminate(
            HirTerminator::Branch {
                cond: ret_missing,
                then_block: ret_finish_bb,
                then_args: missing_args,
                else_block: ret_present_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        self.switch_to_block(ret_present_bb);
        let ret_obj = if asynchronous {
            self.emit_val_op_at(HirOp::Await(ret_call_res), Some(yield_offset))
                .1
        } else {
            ret_call_res
        };
        self.emit_void_at(HirOp::IterCheckObject(ret_obj), None);
        let (_, ret_done) = self.emit_val_op_at(
            HirOp::GetField {
                obj: ret_obj,
                name: done_key,
            },
            None,
        );
        let ret_done_bb = self.alloc_block();
        let ret_yield_args = self.current_ir_mut().hir.push_args(&[ret_obj]);
        self.terminate(
            HirTerminator::Branch {
                cond: ret_done,
                then_block: ret_done_bb,
                then_args: VRegRange::EMPTY,
                else_block: yield_bb,
                else_args: ret_yield_args,
            },
            None,
        );

        self.switch_to_block(ret_done_bb);
        let (_, ret_extracted) = self.emit_val_op_at(
            HirOp::GetField {
                obj: ret_obj,
                name: value_key,
            },
            None,
        );
        self.seal_with_goto(ret_finish_bb, &[ret_extracted]);

        self.switch_to_block(ret_finish_bb);
        self.emit_return_completion(ret_finish_val, yield_span, true)?;

        // throw_bb: `.throw(resume_val)`
        self.switch_to_block(throw_bb);
        let throw_missing = self.current_ir_mut().hir.fresh_vreg();
        let (_, throw_call_res) = self.emit_val_op_at(
            HirOp::IterCallThrow {
                iter,
                arg: resume_val,
                missing_dst: throw_missing,
            },
            None,
        );
        let missing_throw_bb = self.alloc_block();
        let throw_present_bb = self.alloc_block();
        self.terminate(
            HirTerminator::Branch {
                cond: throw_missing,
                then_block: missing_throw_bb,
                then_args: VRegRange::EMPTY,
                else_block: throw_present_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        self.switch_to_block(throw_present_bb);
        let throw_obj = if asynchronous {
            self.emit_val_op_at(HirOp::Await(throw_call_res), Some(yield_offset))
                .1
        } else {
            throw_call_res
        };
        self.emit_void_at(HirOp::IterCheckObject(throw_obj), None);
        let (_, throw_done) = self.emit_val_op_at(
            HirOp::GetField {
                obj: throw_obj,
                name: done_key,
            },
            None,
        );
        let throw_done_args = self.current_ir_mut().hir.push_args(&[throw_obj]);
        let throw_yield_args = self.current_ir_mut().hir.push_args(&[throw_obj]);
        self.terminate(
            HirTerminator::Branch {
                cond: throw_done,
                then_block: end_bb,
                then_args: throw_done_args,
                else_block: yield_bb,
                else_args: throw_yield_args,
            },
            None,
        );

        // missing_throw_bb: close delegate via `.return()` if present, then throw TypeError.
        self.switch_to_block(missing_throw_bb);
        let close_missing = self.current_ir_mut().hir.fresh_vreg();
        let (_, close_res) = self.emit_val_op_at(
            HirOp::IterCallReturnNoArg {
                iter,
                arg: throw_call_res,
                missing_dst: close_missing,
            },
            None,
        );
        let throw_err_bb = self.alloc_block();
        if asynchronous {
            let await_close_bb = self.alloc_block();
            self.terminate(
                HirTerminator::Branch {
                    cond: close_missing,
                    then_block: throw_err_bb,
                    then_args: VRegRange::EMPTY,
                    else_block: await_close_bb,
                    else_args: VRegRange::EMPTY,
                },
                None,
            );
            self.switch_to_block(await_close_bb);
            let _ = self.emit_val_op_at(HirOp::Await(close_res), Some(yield_offset));
            self.seal_with_goto(throw_err_bb, &[]);
        } else {
            self.seal_with_goto(throw_err_bb, &[]);
        }
        self.switch_to_block(throw_err_bb);
        self.terminate(HirTerminator::ThrowIteratorMissingThrow, None);

        // end_bb: extract final `.value`
        self.switch_to_block(end_bb);
        let (_, final_val) = self.emit_val_op_at(
            HirOp::GetField {
                obj: end_iter_res,
                name: value_key,
            },
            None,
        );
        self.release_iter_var(iter);
        Ok(final_val)
    }

    fn yield_has_no_operand(kind: &TokenKind<'_>) -> bool {
        matches!(
            kind,
            TokenKind::Punctuator(
                Punctuator::Semicolon
                    | Punctuator::RightParen
                    | Punctuator::RightBracket
                    | Punctuator::RightBrace
                    | Punctuator::Comma
                    | Punctuator::Colon
            )
        )
    }
}
