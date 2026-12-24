//! Abrupt completion and parser control regions emitting Register HIR.

use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    BlockId, ExecutionKind, HirConstant, HirOp, HirTerminator, IterVar, RegionId, RetVar, VReg,
    VRegRange,
};
use crate::engine::compiler::lexer::{Span, TokenKind};
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::parser::context::{BreakControlContext, BreakControlKind, Parser};
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::value::{JsString, PrimitiveValue as Value};

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn parse_loop_jump_statement(
        &mut self,
        is_continue: bool,
    ) -> Result<(), Error> {
        self.advance()?;

        let label_name = if self.current().line_terminator_before {
            None
        } else if let TokenKind::Identifier(identifier) = &self.current().kind
            && !identifier.escaped_reserved_word
        {
            Some(self.identifier_text(identifier).into_owned())
        } else {
            None
        };
        let target = self
            .current_ir()
            .context
            .break_controls
            .iter()
            .rposition(|control| match label_name.as_deref() {
                Some(label_name) if is_continue => {
                    matches!(
                        control.kind,
                        BreakControlKind::Loop | BreakControlKind::ForIn | BreakControlKind::ForOf
                    ) && control.label_name.as_deref() == Some(label_name)
                }
                Some(label_name) => control.label_name.as_deref() == Some(label_name),
                None if is_continue => {
                    matches!(
                        control.kind,
                        BreakControlKind::Loop | BreakControlKind::ForIn | BreakControlKind::ForOf
                    )
                }
                None => matches!(
                    control.kind,
                    BreakControlKind::Loop
                        | BreakControlKind::ForIn
                        | BreakControlKind::ForOf
                        | BreakControlKind::Switch
                ),
            });
        let Some(target) = target else {
            return Err(self.syntax_here(if label_name.is_some() {
                "break/continue label not found"
            } else if is_continue {
                "continue must be inside loop"
            } else {
                "break must be inside loop or switch"
            }));
        };

        let current_scope = self.current_ir().context.current_scope;
        let saved_region = self.current_region();
        let (target_scope, dest_block, crossed_controls) = {
            let controls = &self.current_ir().context.break_controls;
            let target_control = &controls[target];
            let dest_block = if is_continue {
                target_control.continue_block
            } else {
                target_control.break_block
            };
            let crossed = controls[target + 1..]
                .iter()
                .rev()
                .map(|c| {
                    (
                        c.kind,
                        c.scope,
                        c.outer_region,
                        c.iter_var,
                        c.finally_target,
                        c.has_finally,
                    )
                })
                .collect::<Vec<_>>();
            (target_control.scope, dest_block, crossed)
        };
        if dest_block == BlockId::NONE {
            return Err(Error::internal("break/continue target block was not allocated"));
        }

        let mut cleanup_scope = current_scope;
        for (kind, control_scope, outer_region, iter_var, finally_target, has_finally) in
            crossed_controls
        {
            self.emit_scope_closures(cleanup_scope, control_scope)?;
            cleanup_scope = control_scope;
            match kind {
                BreakControlKind::TryFinally => {
                    // Transition out of this try's catch region before calling finally.
                    let cont_bb = self.alloc_block_in(outer_region);
                    self.seal_with_goto(cont_bb, &[]);
                    self.switch_to_block(cont_bb);
                    if has_finally
                        && let Some((fin_bb, ret_var)) = finally_target
                    {
                        let after_fin = self.alloc_block_in(outer_region);
                        self.terminate(
                            HirTerminator::Gosub {
                                target: fin_bb,
                                ret_var,
                                ret_block: after_fin,
                            },
                            None,
                        );
                        self.switch_to_block(after_fin);
                    }
                }
                BreakControlKind::FinallyBody => {
                    // Leaving a finally body overrides its pending completion;
                    // no stack drop needed because `ret_var` is a local slot.
                }
                BreakControlKind::ForOf | BreakControlKind::DestructuringIterator => {
                    let iter = iter_var.ok_or_else(|| {
                        Error::internal("for-of/destructuring control missing iterator var")
                    })?;
                    let close_bb = self.alloc_block_in(outer_region);
                    self.seal_with_goto(close_bb, &[]);
                    self.switch_to_block(close_bb);
                    self.emit_void_at(HirOp::IterClose(iter), None);
                }
                BreakControlKind::ForOfAssignmentFragment => {
                    return Err(Error::internal(
                        "break/continue crossed a for-of assignment fragment",
                    ));
                }
                BreakControlKind::RegularStatement
                | BreakControlKind::Loop
                | BreakControlKind::ForIn
                | BreakControlKind::Switch => {}
            }
        }
        self.emit_scope_closures(cleanup_scope, target_scope)?;
        self.seal_with_goto(dest_block, &[]);

        if label_name.is_some() {
            self.advance()?;
        }
        self.consume_statement_terminator()?;
        // Continue parsing unreachable trailing statements inside the original region.
        let dead = self.alloc_block_in(saved_region);
        self.switch_to_block(dead);
        Ok(())
    }

    pub(in crate::engine::compiler) fn push_loop_control(
        &mut self,
        label_name: Option<String>,
        break_block: BlockId,
        continue_block: BlockId,
    ) {
        let scope = self.current_ir().context.current_scope;
        let outer_region = self.current_region();
        self.current_ir_mut()
            .context
            .break_controls
            .push(BreakControlContext {
                kind: BreakControlKind::Loop,
                label_name,
                scope,
                outer_region,
                break_block,
                continue_block,
                iter_var: None,
                finally_target: None,
                has_finally: false,
            });
    }

    pub(in crate::engine::compiler) fn push_for_in_control(
        &mut self,
        label_name: Option<String>,
        outer_scope: ScopeId,
        break_block: BlockId,
        continue_block: BlockId,
    ) {
        let outer_region = self.current_region();
        self.current_ir_mut()
            .context
            .break_controls
            .push(BreakControlContext {
                kind: BreakControlKind::ForIn,
                label_name,
                scope: outer_scope,
                outer_region,
                break_block,
                continue_block,
                iter_var: None,
                finally_target: None,
                has_finally: false,
            });
    }

    pub(in crate::engine::compiler) fn push_for_of_control(
        &mut self,
        label_name: Option<String>,
        outer_scope: ScopeId,
        outer_region: RegionId,
        iter_var: IterVar,
        break_block: BlockId,
        continue_block: BlockId,
    ) {
        self.current_ir_mut()
            .context
            .break_controls
            .push(BreakControlContext {
                kind: BreakControlKind::ForOf,
                label_name,
                scope: outer_scope,
                outer_region,
                break_block,
                continue_block,
                iter_var: Some(iter_var),
                finally_target: None,
                has_finally: false,
            });
    }

    pub(in crate::engine::compiler) fn push_destructuring_iterator_control(
        &mut self,
        outer_region: RegionId,
        iter_var: IterVar,
    ) {
        let scope = self.current_ir().context.current_scope;
        self.current_ir_mut()
            .context
            .break_controls
            .push(BreakControlContext {
                kind: BreakControlKind::DestructuringIterator,
                label_name: None,
                scope,
                outer_region,
                break_block: BlockId::NONE,
                continue_block: BlockId::NONE,
                iter_var: Some(iter_var),
                finally_target: None,
                has_finally: false,
            });
    }

    pub(in crate::engine::compiler) fn pop_destructuring_iterator_control(
        &mut self,
    ) -> Result<(), Error> {
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::DestructuringIterator {
            return Err(Error::internal(
                "destructuring iterator control stack is unbalanced",
            ));
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn push_for_of_assignment_fragment_control(
        &mut self,
        outer_region: RegionId,
        iter_var: IterVar,
    ) {
        let scope = self.current_ir().context.current_scope;
        self.current_ir_mut()
            .context
            .break_controls
            .push(BreakControlContext {
                kind: BreakControlKind::ForOfAssignmentFragment,
                label_name: None,
                scope,
                outer_region,
                break_block: BlockId::NONE,
                continue_block: BlockId::NONE,
                iter_var: Some(iter_var),
                finally_target: None,
                has_finally: false,
            });
    }

    pub(in crate::engine::compiler) fn pop_for_of_assignment_fragment_control(
        &mut self,
    ) -> Result<(), Error> {
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::ForOfAssignmentFragment {
            return Err(Error::internal(
                "for-of assignment fragment control stack is unbalanced",
            ));
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn push_break_control(
        &mut self,
        kind: BreakControlKind,
        label_name: Option<String>,
        break_block: BlockId,
        continue_block: BlockId,
    ) {
        let scope = self.current_ir().context.current_scope;
        let outer_region = self.current_region();
        self.current_ir_mut()
            .context
            .break_controls
            .push(BreakControlContext {
                kind,
                label_name,
                scope,
                outer_region,
                break_block,
                continue_block,
                iter_var: None,
                finally_target: None,
                has_finally: false,
            });
    }

    pub(in crate::engine::compiler) fn push_try_finally_control(
        &mut self,
        outer_region: RegionId,
        finally_target: Option<(BlockId, RetVar)>,
    ) {
        let scope = self.current_ir().context.current_scope;
        self.current_ir_mut()
            .context
            .break_controls
            .push(BreakControlContext {
                kind: BreakControlKind::TryFinally,
                label_name: None,
                scope,
                outer_region,
                break_block: BlockId::NONE,
                continue_block: BlockId::NONE,
                iter_var: None,
                finally_target,
                has_finally: finally_target.is_some(),
            });
    }

    pub(in crate::engine::compiler) fn pop_break_control(
        &mut self,
    ) -> Result<BreakControlContext, Error> {
        self.current_ir_mut()
            .context
            .break_controls
            .pop()
            .ok_or_else(|| Error::internal("break control stack underflow"))
    }

    pub(in crate::engine::compiler) fn finish_control_statement(&mut self) {
        self.clear_tail_refs();
        self.anonymous_function_definition = None;
    }

    /// Emit QuickJS's shared return path for an already-evaluated `value: VReg`.
    /// Unwinds enclosing iterator records and `finally` blocks from inner to
    /// outer while keeping `value` alive across every cleanup step.
    pub(in crate::engine::compiler) fn emit_return_completion(
        &mut self,
        mut value: VReg,
        return_span: Span,
        await_async_generator_value: bool,
    ) -> Result<(), Error> {
        let return_site = source_offset(return_span)?;
        if await_async_generator_value
            && self.current_ir().execution_kind == ExecutionKind::AsyncGenerator
        {
            let (_, awaited) = self.emit_val_op_at(HirOp::Await(value), Some(return_site));
            value = awaited;
        }
        let async_iterator_return =
            if self.current_ir().execution_kind == ExecutionKind::AsyncGenerator
                && self
                    .current_ir()
                    .context
                    .break_controls
                    .iter()
                    .any(|control| {
                        matches!(
                            control.kind,
                            BreakControlKind::DestructuringIterator | BreakControlKind::ForOf
                        )
                    })
            {
                Some(self.add_constant(HirConstant::Primitive(Value::String(
                    JsString::from_static("return"),
                )))?)
            } else {
                None
            };

        let unwind_controls = self
            .current_ir()
            .context
            .break_controls
            .iter()
            .rev()
            .filter_map(|c| {
                matches!(
                    c.kind,
                    BreakControlKind::DestructuringIterator
                        | BreakControlKind::ForOfAssignmentFragment
                        | BreakControlKind::ForOf
                        | BreakControlKind::TryFinally
                )
                .then_some((
                    c.kind,
                    c.outer_region,
                    c.iter_var,
                    c.finally_target,
                    c.has_finally,
                ))
            })
            .collect::<Vec<_>>();

        for (kind, outer_region, iter_var, finally_target, has_finally) in unwind_controls {
            match kind {
                BreakControlKind::DestructuringIterator | BreakControlKind::ForOf => {
                    let iter = iter_var.ok_or_else(|| {
                        Error::internal("return unwind targeted an invalid iterator record")
                    })?;
                    let close_bb = self.alloc_block_in(outer_region);
                    self.seal_with_goto(close_bb, &[]);
                    self.switch_to_block(close_bb);
                    if let Some(return_name) = async_iterator_return {
                        // Detach iterator object, look up `.return`, call if non-nullish,
                        // check object before awaiting.
                        let (_, iter_obj) = self.emit_val_op_at(HirOp::IterObject(iter), None);
                        let (_, ret_method) = self.emit_val_op_at(
                            HirOp::GetField {
                                obj: iter_obj,
                                name: return_name,
                            },
                            None,
                        );
                        let missing_bb = self.alloc_block_in(outer_region);
                        let call_bb = self.alloc_block_in(outer_region);
                        self.terminate(
                            HirTerminator::BranchNullish {
                                val: ret_method,
                                nullish_block: missing_bb,
                                nullish_args: VRegRange::EMPTY,
                                non_nullish_block: call_bb,
                                non_nullish_args: VRegRange::EMPTY,
                            },
                            None,
                        );
                        self.switch_to_block(call_bb);
                        let range = self.current_ir_mut().hir.push_args(&[ret_method]);
                        let (_, call_res) = self.emit_val_op_at(
                            HirOp::CallMethod {
                                recv: iter_obj,
                                args: range,
                            },
                            None,
                        );
                        self.emit_void_at(HirOp::IterCheckObject(call_res), None);
                        let _ = self.emit_val_op_at(HirOp::Await(call_res), None);
                        self.seal_with_goto(missing_bb, &[]);
                        self.switch_to_block(missing_bb);
                    } else {
                        self.emit_void_at(HirOp::IterClose(iter), None);
                    }
                }
                BreakControlKind::ForOfAssignmentFragment => {
                    // Abandon outer iterator record without calling IteratorClose.
                    let cont_bb = self.alloc_block_in(outer_region);
                    self.seal_with_goto(cont_bb, &[]);
                    self.switch_to_block(cont_bb);
                }
                BreakControlKind::TryFinally => {
                    let cont_bb = self.alloc_block_in(outer_region);
                    self.seal_with_goto(cont_bb, &[]);
                    self.switch_to_block(cont_bb);
                    if has_finally
                        && let Some((fin_bb, ret_var)) = finally_target
                    {
                        let after_fin = self.alloc_block_in(outer_region);
                        self.terminate(
                            HirTerminator::Gosub {
                                target: fin_bb,
                                ret_var,
                                ret_block: after_fin,
                            },
                            None,
                        );
                        self.switch_to_block(after_fin);
                    }
                }
                _ => unreachable!(),
            }
        }

        let term = if self.current_ir().derived_class_constructor {
            let this_local = self
                .current_ir()
                .this_local
                .ok_or_else(|| Error::internal("derived constructor has no this binding"))?;
            HirTerminator::ReturnDerived {
                val: value,
                this_local,
            }
        } else {
            HirTerminator::Return(value)
        };
        self.terminate(term, Some(return_site));
        Ok(())
    }
}
