//! Own the single `HirFunction` allocation during parsing and consume temporary
//! parser state immediately on finish.

use super::context::{
    AnonymousFunctionDefinition, FunctionParseContext, Parser, PendingIdentRef, PendingMemberRef,
};
use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{
    BlockId, FunctionHirOptions, FunctionKind, FunctionSourceInfo, HirConstant, HirFunction,
    HirInsn, HirOp, HirTerminator, IdentAccess, IterVar, ParentLink, PrivateAccess, RegionId,
    RetVar, UnresolvedIdentOp, UnresolvedPrivateOp, VReg,
};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::{NameId, NameTable};
use crate::engine::value::{JsString, PrimitiveValue as Value};
use crate::source::SourceOffset;
use std::ops::{Deref, DerefMut};

#[derive(Debug)]
pub(in crate::engine::compiler) struct FunctionBuilder {
    pub(in crate::engine::compiler) hir: Box<HirFunction>,
    pub(in crate::engine::compiler) context: ParseContextStorage,
}

impl FunctionBuilder {
    pub(in crate::engine::compiler) fn new(
        parent: Option<ParentLink>,
        kind: FunctionKind,
        source: FunctionSourceInfo,
        options: FunctionHirOptions,
        names: &mut NameTable,
    ) -> Result<Self, Error> {
        let hir = HirFunction::new(parent, kind, source, options, names)?;
        let context = FunctionParseContext::new(hir.body_scope);
        Ok(Self {
            hir: Box::new(hir),
            context: ParseContextStorage(Some(Box::new(context))),
        })
    }

    /// Release construction-only state as soon as a function body is complete.
    pub(in crate::engine::compiler) fn finish_parsing(&mut self) -> Result<(), Error> {
        let Some(context) = self.context.0.take() else {
            return Ok(());
        };
        if context.current_scope != self.hir.body_scope {
            return Err(Error::internal("function scope roots are malformed"));
        }
        if !context.break_controls.is_empty() {
            return Err(Error::internal("function parser controls are not closed"));
        }
        self.hir.body_parsed = context.in_function_body;
        self.hir.release_growth();
        Ok(())
    }

    pub(in crate::engine::compiler) fn finish(mut self) -> Result<Box<HirFunction>, Error> {
        self.finish_parsing()?;
        Ok(self.hir)
    }
}

#[derive(Debug)]
pub(in crate::engine::compiler) struct ParseContextStorage(Option<Box<FunctionParseContext>>);

impl Deref for ParseContextStorage {
    type Target = FunctionParseContext;
    fn deref(&self) -> &Self::Target {
        self.0.as_deref().expect("function is still being parsed")
    }
}

impl DerefMut for ParseContextStorage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
            .as_deref_mut()
            .expect("function is still being parsed")
    }
}

impl Deref for FunctionBuilder {
    type Target = HirFunction;
    fn deref(&self) -> &HirFunction {
        &self.hir
    }
}

impl DerefMut for FunctionBuilder {
    fn deref_mut(&mut self) -> &mut HirFunction {
        &mut self.hir
    }
}

impl<'source> Parser<'source> {
    #[inline]
    pub(in crate::engine::compiler) fn current_block(&self) -> BlockId {
        self.current_ir().context.current_block
    }

    #[inline]
    pub(in crate::engine::compiler) fn current_region(&self) -> RegionId {
        self.current_ir().context.current_region
    }

    /// Allocate a new block in the current exception/iterator region.
    #[inline]
    pub(in crate::engine::compiler) fn alloc_block(&mut self) -> BlockId {
        let region = self.current_region();
        self.current_ir_mut().hir.alloc_block(region)
    }

    /// Allocate a new block in an explicit region.
    #[inline]
    pub(in crate::engine::compiler) fn alloc_block_in(&mut self, region: RegionId) -> BlockId {
        self.current_ir_mut().hir.alloc_block(region)
    }

    /// Allocate or reuse a 3-slot iterator record variable (nesting-depth pooled).
    pub(in crate::engine::compiler) fn acquire_iter_var(&mut self) -> Result<IterVar, Error> {
        let f = self.current_ir_mut();
        if let Some(iter) = f.context.free_iter_vars.pop() {
            return Ok(iter);
        }
        f.hir.alloc_iter_var()
    }

    /// Return a finished iterator record variable to the function's reuse pool.
    #[inline]
    pub(in crate::engine::compiler) fn release_iter_var(&mut self, iter: IterVar) {
        self.current_ir_mut().context.free_iter_vars.push(iter);
    }

    /// Allocate or reuse a `finally` return-PC variable (nesting-depth pooled).
    /// Returns `(ret_var, was_freshly_allocated)`.
    pub(in crate::engine::compiler) fn acquire_ret_var(&mut self) -> Result<(RetVar, bool), Error> {
        let f = self.current_ir_mut();
        if let Some(rv) = f.context.free_ret_vars.pop() {
            return Ok((rv, false));
        }
        Ok((f.hir.alloc_ret_var()?, true))
    }

    /// Return a finished `finally` return-PC variable to the reuse pool (or pop
    /// `hir.ret_vars` back when unused by a `try..catch` without `finally`).
    /// Keep `try..finally` return-PC vars distinct until a high watermark so
    /// CFG `Ret` edges never alias across unrelated `finally` blocks in normal code.
    #[inline]
    pub(in crate::engine::compiler) fn release_ret_var(
        &mut self,
        rv: RetVar,
        used: bool,
        fresh: bool,
    ) {
        let f = self.current_ir_mut();
        if !used {
            if fresh && rv.0 + 1 == f.hir.ret_vars {
                f.hir.ret_vars -= 1;
            } else {
                f.context.free_ret_vars.push(rv);
            }
        } else if f.hir.ret_vars >= 128 {
            f.context.free_ret_vars.push(rv);
        }
    }

    /// Switch emission to `block` (and synchronize `current_region`).
    #[inline]
    pub(in crate::engine::compiler) fn switch_to_block(&mut self, block: BlockId) {
        let f = self.current_ir_mut();
        let region = f.hir.blocks[block.index()].region;
        f.context.current_block = block;
        f.context.current_region = region;
        f.context.last_member_ref = None;
        f.context.last_ident_ref = None;
        f.context.last_optional_chain = None;
    }

    /// If the current block is not terminated, emit `Goto { target, args }`.
    pub(in crate::engine::compiler) fn seal_with_goto(&mut self, target: BlockId, args: &[VReg]) {
        let f = self.current_ir_mut();
        let bb = f.context.current_block;
        if !f.hir.blocks[bb.index()].is_terminated() {
            let range = f.hir.push_args(args);
            f.hir.blocks[bb.index()].term = HirTerminator::Goto {
                target,
                args: range,
            };
        }
    }

    /// Set the current block's terminator (if not already terminated) and optional site.
    pub(in crate::engine::compiler) fn terminate(
        &mut self,
        term: HirTerminator,
        site: Option<SourceOffset>,
    ) {
        let f = self.current_ir_mut();
        let bb = f.context.current_block;
        if !f.hir.blocks[bb.index()].is_terminated() {
            f.hir.blocks[bb.index()].term = term;
            if let Some(site) = site {
                f.hir.blocks[bb.index()].term_site = site.get();
            }
        }
    }

    /// Update the logical stack depth peak with `current_depth + extra`.
    #[inline]
    pub(in crate::engine::compiler) fn record_compat_extra(&mut self, extra: usize) {
        let f = self.current_ir_mut();
        let bb = f.context.current_block;
        let peak = f.context.compat_depth.saturating_add(extra);
        f.hir.record_compat_peak(bb, peak);
    }

    /// Push a computed `VReg` onto the parser's internal expression stack.
    #[inline]
    pub(in crate::engine::compiler) fn push_val(&mut self, val: VReg) {
        let f = self.current_ir_mut();
        f.context.expr_stack.push(val);
        f.context.compat_depth += 1;
        let bb = f.context.current_block;
        let peak = f.context.compat_depth;
        f.hir.record_compat_peak(bb, peak);
    }

    /// Pop the top `VReg` from the parser's internal expression stack.
    #[inline]
    pub(in crate::engine::compiler) fn pop_val(&mut self) -> Result<VReg, Error> {
        let f = self.current_ir_mut();
        let val = f
            .context
            .expr_stack
            .pop()
            .ok_or_else(|| Error::internal("parser expression stack underflow"))?;
        f.context.compat_depth = f.context.compat_depth.saturating_sub(1);
        Ok(val)
    }

    /// Peek at the top `VReg` on the parser's internal expression stack.
    #[inline]
    pub(in crate::engine::compiler) fn peek_val(&self) -> Result<VReg, Error> {
        self.current_ir()
            .context
            .expr_stack
            .last()
            .copied()
            .ok_or_else(|| Error::internal("parser expression stack is empty"))
    }

    /// Emit a value-producing HIR op into the current block, returning `(insn_index, dst)`.
    pub(in crate::engine::compiler) fn emit_val_op_at(
        &mut self,
        op: HirOp,
        site: Option<SourceOffset>,
    ) -> (usize, VReg) {
        let f = self.current_ir_mut();
        if matches!(op, HirOp::EvalCall { .. } | HirOp::EvalCallSpread { .. }) {
            f.hir.has_direct_eval = true;
        }
        let bb = f.context.current_block;
        let dst = f.hir.fresh_vreg();
        let idx = f.hir.blocks[bb.index()].ops.len();
        f.hir.blocks[bb.index()]
            .ops
            .push(HirInsn::new(dst, site, op));
        (idx, dst)
    }

    /// Emit a value-producing HIR op and push its `VReg` onto `expr_stack`.
    pub(in crate::engine::compiler) fn emit_push_at(
        &mut self,
        op: HirOp,
        site: Option<SourceOffset>,
    ) -> (usize, VReg) {
        let (idx, dst) = self.emit_val_op_at(op, site);
        self.push_val(dst);
        (idx, dst)
    }

    /// Emit a side-effect-only HIR op (`dst = VReg::NONE`), returning its insn index.
    pub(in crate::engine::compiler) fn emit_void_at(
        &mut self,
        op: HirOp,
        site: Option<SourceOffset>,
    ) -> usize {
        let f = self.current_ir_mut();
        let bb = f.context.current_block;
        let idx = f.hir.blocks[bb.index()].ops.len();
        f.hir.blocks[bb.index()]
            .ops
            .push(HirInsn::new(VReg::NONE, site, op));
        idx
    }

    pub(in crate::engine::compiler) fn clear_tail_refs(&mut self) {
        let ctx = &mut self.current_ir_mut().context;
        ctx.last_member_ref = None;
        ctx.last_ident_ref = None;
        ctx.last_optional_chain = None;
    }

    pub(in crate::engine::compiler) fn add_constant(
        &mut self,
        constant: HirConstant,
    ) -> Result<u32, Error> {
        self.current_ir_mut().hir.append_constant(constant)
    }

    pub(in crate::engine::compiler) fn emit_value(&mut self, value: Value) -> Result<VReg, Error> {
        self.emit_value_with_site(value, None)
    }

    pub(in crate::engine::compiler) fn emit_atom_string(
        &mut self,
        value: JsString,
    ) -> Result<VReg, Error> {
        let index = self.add_constant(HirConstant::AtomString(value))?;
        Ok(self.emit_push_at(HirOp::Const(index), None).1)
    }

    pub(in crate::engine::compiler) fn emit_value_with_site(
        &mut self,
        value: Value,
        site: Option<SourceOffset>,
    ) -> Result<VReg, Error> {
        if let Value::Int(n) = value {
            return Ok(self.emit_push_at(HirOp::ConstInt(n), site).1);
        }
        let index = self.add_constant(HirConstant::Primitive(value))?;
        Ok(self.emit_push_at(HirOp::Const(index), site).1)
    }

    pub(in crate::engine::compiler) fn emit_undef(&mut self) -> VReg {
        self.emit_push_at(HirOp::Undefined, None).1
    }

    pub(in crate::engine::compiler) fn emit_null(&mut self) -> VReg {
        self.emit_push_at(HirOp::Null, None).1
    }

    pub(in crate::engine::compiler) fn emit_bool(&mut self, v: bool) -> VReg {
        let op = if v { HirOp::True } else { HirOp::False };
        self.emit_push_at(op, None).1
    }

    pub(in crate::engine::compiler) fn take_anonymous_function_definition(
        &mut self,
    ) -> Option<AnonymousFunctionDefinition> {
        self.anonymous_function_definition.take()
    }

    /// Emit `SetName` / `SetNameComputed` for an anonymous function or class
    /// definition whose `VReg` is `func`.
    pub(in crate::engine::compiler) fn emit_anonymous_set_name_fixed(
        &mut self,
        definition: AnonymousFunctionDefinition,
        func: VReg,
        name_const: u32,
    ) -> Result<(), Error> {
        match definition {
            AnonymousFunctionDefinition::Function => {
                self.emit_void_at(
                    HirOp::SetName {
                        func,
                        name: name_const,
                    },
                    None,
                );
                Ok(())
            }
            AnonymousFunctionDefinition::Class {
                owner,
                static_initializer_start: Some((bb, at, ctor)),
            } => {
                if owner != self.current_function {
                    return Err(Error::internal(
                        "anonymous class static initializer changed defining function",
                    ));
                }
                self.current_ir_mut().hir.blocks[bb.index()].ops.insert(
                    at,
                    HirInsn::new(
                        VReg::NONE,
                        None,
                        HirOp::SetName {
                            func: ctor,
                            name: name_const,
                        },
                    ),
                );
                Ok(())
            }
            AnonymousFunctionDefinition::Class {
                static_initializer_start: None,
                ..
            } => {
                self.emit_void_at(
                    HirOp::SetName {
                        func,
                        name: name_const,
                    },
                    None,
                );
                Ok(())
            }
        }
    }

    pub(in crate::engine::compiler) fn emit_anonymous_set_name_computed(
        &mut self,
        definition: AnonymousFunctionDefinition,
        func: VReg,
        key: VReg,
    ) -> Result<(), Error> {
        match definition {
            AnonymousFunctionDefinition::Function => {
                self.emit_void_at(HirOp::SetNameComputed { func, key }, None);
                Ok(())
            }
            AnonymousFunctionDefinition::Class {
                owner,
                static_initializer_start: Some((bb, at, ctor)),
            } => {
                if owner != self.current_function {
                    return Err(Error::internal(
                        "anonymous class static initializer changed defining function",
                    ));
                }
                self.current_ir_mut().hir.blocks[bb.index()].ops.insert(
                    at,
                    HirInsn::new(VReg::NONE, None, HirOp::SetNameComputed { func: ctor, key }),
                );
                Ok(())
            }
            AnonymousFunctionDefinition::Class {
                static_initializer_start: None,
                ..
            } => {
                self.emit_void_at(HirOp::SetNameComputed { func, key }, None);
                Ok(())
            }
        }
    }

    /// Emit an unresolved identifier access into the current block.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine::compiler) fn emit_unresolved_ident(
        &mut self,
        name: NameId,
        span: Span,
        scope: ScopeId,
        access: IdentAccess,
        val: VReg,
        env: VReg,
        site: Option<SourceOffset>,
    ) -> Result<(usize, VReg), Error> {
        let f = self.current_ir_mut();
        let span_id = f.hir.cold.add_span(span)?;
        let idx = u32::try_from(f.hir.cold.unresolved_idents.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many compiler operands"))?;
        f.hir.cold.unresolved_idents.push(UnresolvedIdentOp {
            name,
            span: span_id,
            scope,
            access,
            val,
            env,
        });
        let produces_value = matches!(
            access,
            IdentAccess::Get
                | IdentAccess::GetOrUndefined
                | IdentAccess::Delete
                | IdentAccess::PrepareRef
        );
        if produces_value {
            let (op_idx, dst) = self.emit_val_op_at(HirOp::UnresolvedIdent(idx), site);
            Ok((op_idx, dst))
        } else {
            let op_idx = self.emit_void_at(HirOp::UnresolvedIdent(idx), site);
            Ok((op_idx, VReg::NONE))
        }
    }

    /// Emit an identifier read and record it as `last_ident_ref`.
    pub(in crate::engine::compiler) fn emit_ident_get(
        &mut self,
        name: NameId,
        span: Span,
        site: Option<SourceOffset>,
    ) -> Result<VReg, Error> {
        let scope = self.current_ir().context.current_scope;
        let bb = self.current_block();
        let (insn_index, dst) = self.emit_unresolved_ident(
            name,
            span,
            scope,
            IdentAccess::Get,
            VReg::NONE,
            VReg::NONE,
            site,
        )?;
        self.push_val(dst);
        self.current_ir_mut().context.last_ident_ref = Some(PendingIdentRef {
            block: bb,
            insn_index,
            result: dst,
            name,
            span,
            scope,
        });
        Ok(dst)
    }

    /// Emit an identifier write consuming `val`.
    pub(in crate::engine::compiler) fn emit_ident_write(
        &mut self,
        name: NameId,
        span: Span,
        scope: ScopeId,
        access: IdentAccess,
        val: VReg,
        site: Option<SourceOffset>,
    ) -> Result<(), Error> {
        self.emit_unresolved_ident(name, span, scope, access, val, VReg::NONE, site)?;
        Ok(())
    }

    /// Emit an unresolved private-field operation.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine::compiler) fn emit_unresolved_private(
        &mut self,
        name: NameId,
        span: Span,
        scope: ScopeId,
        access: PrivateAccess,
        obj: VReg,
        val: VReg,
        site: Option<SourceOffset>,
    ) -> Result<(usize, VReg), Error> {
        let f = self.current_ir_mut();
        let span_id = f.hir.cold.add_span(span)?;
        let idx = u32::try_from(f.hir.cold.unresolved_privates.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many compiler operands"))?;
        f.hir.cold.unresolved_privates.push(UnresolvedPrivateOp {
            name,
            span: span_id,
            scope,
            access,
            obj,
            val,
        });
        let produces_value = matches!(access, PrivateAccess::Get | PrivateAccess::In);
        if produces_value {
            Ok(self.emit_val_op_at(HirOp::UnresolvedPrivate(idx), site))
        } else {
            let op_idx = self.emit_void_at(HirOp::UnresolvedPrivate(idx), site);
            Ok((op_idx, VReg::NONE))
        }
    }

    pub(in crate::engine::compiler) fn set_last_member_ref(&mut self, info: PendingMemberRef) {
        self.current_ir_mut().context.last_member_ref = Some(info);
    }

    pub(in crate::engine::compiler) fn current_ir(&self) -> &FunctionBuilder {
        &self.functions[self.current_function]
    }

    pub(in crate::engine::compiler) fn current_ir_mut(&mut self) -> &mut FunctionBuilder {
        &mut self.functions[self.current_function]
    }

    pub(in crate::engine::compiler) fn eval_ret_local(&self) -> Result<u16, Error> {
        self.current_ir()
            .eval_ret_local
            .ok_or_else(|| Error::internal("script compiler has no eval completion local"))
    }
}
