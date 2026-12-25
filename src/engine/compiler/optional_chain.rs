//! Optional-chain parsing and control-flow lowering into Register HIR.
//!
//! Each nullish test branches with `BranchNullish` to a short-circuit block
//! producing `undefined` (or `true` when rewritten by `delete o?.p`). Every
//! short-circuit edge and the non-nullish continuation converge on one join
//! block via block parameters, supporting grouped method calls `(o?.m)()`
//! cleanly by adding a receiver parameter to the join block.

use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    BlockId, HirConstant, HirInsn, HirOp, HirTerminator, VReg, VRegRange,
};
use crate::engine::compiler::lexer::{Punctuator, Span, TokenKind};
use crate::engine::compiler::parser::context::{MemberReference, Parser, PendingMemberRef};
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::compiler::stack_guard::ParserStackFrame;
use crate::engine::value::PrimitiveValue as Value;

#[derive(Clone, Copy, Debug)]
struct OptionalChainShortCircuit {
    block: BlockId,
    fallback_insn: usize,
    fallback_vreg: VReg,
}

#[derive(Debug, Default)]
pub(super) struct PendingOptionalChain {
    short_circuits: Vec<OptionalChainShortCircuit>,
}

/// Marker retained across parentheses until an outer operation composes the
/// chain value or promotes its terminal member reference for a grouped call
/// or `delete`.
#[derive(Clone, Debug)]
pub(super) struct FinalizedOptionalChain {
    short_circuits: Vec<OptionalChainShortCircuit>,
    pub(super) join_block: BlockId,
    pub(super) join_val: VReg,
    pub(super) non_nullish_block: BlockId,
    pub(super) terminal_member: Option<PendingMemberRef>,
}

impl<'source> Parser<'source> {
    /// Test `base` for `null`/`undefined`; short-circuit if nullish, else
    /// continue in a fresh block with `base` still valid.
    pub(super) fn emit_optional_chain_test(
        &mut self,
        chain: &mut PendingOptionalChain,
        base: VReg,
    ) -> Result<(), Error> {
        let nullish_bb = self.alloc_block();
        let continue_bb = self.alloc_block();
        self.terminate(
            HirTerminator::BranchNullish {
                val: base,
                nullish_block: nullish_bb,
                nullish_args: VRegRange::EMPTY,
                non_nullish_block: continue_bb,
                non_nullish_args: VRegRange::EMPTY,
            },
            None,
        );
        self.switch_to_block(nullish_bb);
        let (fallback_insn, fallback_vreg) = self.emit_val_op_at(HirOp::Undefined, None);
        chain.short_circuits.push(OptionalChainShortCircuit {
            block: nullish_bb,
            fallback_insn,
            fallback_vreg,
        });
        self.switch_to_block(continue_bb);
        Ok(())
    }

    pub(super) fn parse_optional_member_suffix(&mut self, member_span: Span) -> Result<(), Error> {
        let obj = self.pop_val()?;
        let site = source_offset(member_span)?;
        if self.is_punctuator(Punctuator::LeftBracket) {
            self.advance_expression_start()?;
            self.add_compat_depth(1);
            self.parse_recursion(ParserStackFrame::MemberAccess, Self::parse_expression)?;
            let key = self.pop_val()?;
            self.sub_compat_depth(1);
            self.expect_punctuator(Punctuator::RightBracket)?;
            let bb = self.current_block();
            let (insn_index, result) = self.emit_push_at(HirOp::GetElem { obj, key }, Some(site));
            self.set_last_member_ref(PendingMemberRef {
                block: bb,
                insn_index,
                result,
                kind: MemberReference::Computed { obj, key, site },
            });
            self.anonymous_function_definition = None;
            return Ok(());
        }

        let token = *self.current();
        let name = match token.kind {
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
                self.anonymous_function_definition = None;
                return Ok(());
            }
            TokenKind::Identifier(identifier) => self.intern_identifier(&identifier),
            TokenKind::Keyword(keyword) => self.intern_name(keyword.as_str()),
            _ => return Err(self.syntax_here("expecting field name")),
        };
        self.advance()?;
        let value = self.names.js_string(name)?;
        let key = self.add_constant(HirConstant::Primitive(Value::String(value)))?;
        let bb = self.current_block();
        let (insn_index, result) =
            self.emit_push_at(HirOp::GetField { obj, name: key }, Some(site));
        self.set_last_member_ref(PendingMemberRef {
            block: bb,
            insn_index,
            result,
            kind: MemberReference::Field { obj, key, site },
        });
        self.anonymous_function_definition = None;
        Ok(())
    }

    pub(super) fn finish_optional_chain(
        &mut self,
        chain: PendingOptionalChain,
    ) -> Result<(), Error> {
        if chain.short_circuits.is_empty() {
            return Err(Error::internal(
                "optional chain finished without a nullish edge",
            ));
        }
        let non_nullish_block = self.current_block();
        let final_val = self.pop_val()?;
        let terminal_member = self.current_ir().context.last_member_ref.and_then(|m| {
            let block_len = self.current_op_len();
            if m.block == non_nullish_block
                && m.insn_index + 1 == block_len
                && m.result == final_val
            {
                Some(m)
            } else {
                None
            }
        });
        let terminal_is_private =
            terminal_member.is_some_and(|m| matches!(m.kind, MemberReference::Private { .. }));

        let join_block = self.alloc_block();
        let join_val = self.current_ir_mut().hir.add_block_param(join_block);
        self.seal_with_goto(join_block, &[final_val]);

        if !self.is_summary() {
            for sc in &chain.short_circuits {
                let range = self.current_ir_mut().hir.push_args(&[sc.fallback_vreg]);
                self.current_ir_mut().hir.blocks[sc.block.index()].term = HirTerminator::Goto {
                    target: join_block,
                    args: range,
                };
            }
        }

        self.switch_to_block(join_block);
        self.push_val(join_val);
        // QuickJS preserves only public field/computed references across `(o?.m)()`.
        self.current_ir_mut().context.last_optional_chain = Some(FinalizedOptionalChain {
            short_circuits: chain.short_circuits,
            join_block,
            join_val,
            non_nullish_block,
            terminal_member: (!terminal_is_private).then_some(terminal_member).flatten(),
        });
        Ok(())
    }

    /// Promote a grouped `(o?.m)` into `(receiver, callee)` for a method call
    /// or tagged template.
    pub(super) fn promote_optional_chain_for_call(
        &mut self,
    ) -> Result<Option<(VReg, VReg)>, Error> {
        let Some(chain) = self.current_ir().context.last_optional_chain.clone() else {
            return Ok(None);
        };
        let Some(member) = chain.terminal_member else {
            return Ok(None);
        };
        let top = self.peek_val()?;
        if top != chain.join_val {
            return Ok(None);
        }
        let obj = match member.kind {
            MemberReference::Field { obj, .. } | MemberReference::Computed { obj, .. } => obj,
            _ => return Ok(None),
        };
        self.current_ir_mut().context.last_optional_chain = None;
        let _ = self.pop_val()?;
        let join_recv = self.current_ir_mut().hir.add_block_param(chain.join_block);
        if !self.is_summary() {
            let non_nullish_args = self.current_ir_mut().hir.push_args(&[member.result, obj]);
            self.current_ir_mut().hir.blocks[chain.non_nullish_block.index()].term =
                HirTerminator::Goto {
                    target: chain.join_block,
                    args: non_nullish_args,
                };
            for sc in &chain.short_circuits {
                let sc_args = self
                    .current_ir_mut()
                    .hir
                    .push_args(&[sc.fallback_vreg, sc.fallback_vreg]);
                self.current_ir_mut().hir.blocks[sc.block.index()].term = HirTerminator::Goto {
                    target: chain.join_block,
                    args: sc_args,
                };
            }
        }
        Ok(Some((join_recv, chain.join_val)))
    }

    /// Rewrite `delete o?.m` / `delete o?.[k]` so the non-nullish branch deletes
    /// and every nullish short-circuit returns `true`.
    pub(super) fn rewrite_optional_chain_delete(
        &mut self,
        chain: FinalizedOptionalChain,
    ) -> Result<bool, Error> {
        let Some(member) = chain.terminal_member else {
            return Ok(false);
        };
        let top = self.peek_val()?;
        if top != chain.join_val {
            return Ok(false);
        }
        let delete_op = match member.kind {
            MemberReference::Field { obj, key, .. } => HirOp::DeleteField { obj, name: key },
            MemberReference::Computed { obj, key, .. } => HirOp::DeleteElem { obj, key },
            _ => return Ok(false),
        };
        let site = match member.kind {
            MemberReference::Field { site, .. } | MemberReference::Computed { site, .. } => site,
            _ => unreachable!(),
        };
        if !self.is_summary() {
            // Replace the terminal GetField/GetElem in `non_nullish_block` in-place
            // with DeleteField/DeleteElem writing the same `member.result` VReg!
            {
                let ops =
                    &mut self.current_ir_mut().hir.blocks[chain.non_nullish_block.index()].ops;
                ops[member.insn_index] = HirInsn::new(member.result, Some(site), delete_op);
            }
            // Rewrite each nullish short-circuit fallback `Undefined` -> `True`.
            for sc in &chain.short_circuits {
                let insn =
                    &mut self.current_ir_mut().hir.blocks[sc.block.index()].ops[sc.fallback_insn];
                if insn.op != HirOp::Undefined {
                    return Err(Error::internal(
                        "optional chain delete fallback was already rewritten",
                    ));
                }
                insn.op = HirOp::True;
            }
        }
        self.clear_tail_refs();
        Ok(true)
    }
}
