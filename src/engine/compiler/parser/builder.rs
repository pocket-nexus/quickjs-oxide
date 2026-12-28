//! Own the single `HirFunction` allocation during parsing and consume temporary
//! parser state immediately on finish.

use super::context::{
    AnonymousFunctionDefinition, FunctionParseContext, ParseMode, Parser, PendingIdentRef,
    PendingMemberRef,
};
use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{
    BlockId, FunctionBodyKind, FunctionHirOptions, FunctionId, FunctionKind, FunctionSourceInfo,
    HirConstant, HirFunction, HirInsn, HirOp, HirTerminator, IdentAccess, IterVar, LexerCheckpoint,
    ParentLink, PrivateAccess, RegionId, RetVar, SummaryRef, UnresolvedIdentOp,
    UnresolvedPrivateOp, VReg,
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

    pub(in crate::engine::compiler) fn new_summary(
        parent: Option<ParentLink>,
        kind: FunctionKind,
        source: FunctionSourceInfo,
        options: FunctionHirOptions,
        names: &mut NameTable,
        body_kind: FunctionBodyKind,
    ) -> Result<Self, Error> {
        let hir = HirFunction::new_summary(parent, kind, source, options, names, body_kind)?;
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
        if let Some(outline) = self.hir.outline.as_deref_mut() {
            outline.parsed_local_count = self.hir.locals.len();
            outline.parsed_binding_count = self.hir.bindings.len();
            outline.summary_block_count = context.summary_block_count;
            outline.summary_const_count = context.summary_const_count;
            let entry_ops = if context.current_block == BlockId::ENTRY {
                context
                    .summary_entry_op_count
                    .saturating_add(context.summary_op_len)
            } else {
                context.summary_entry_op_count
            };
            outline.summary_entry_op_count = u32::try_from(entry_ops).unwrap_or(u32::MAX);
            outline.summary_ident_ref_count =
                u32::try_from(outline.summary_refs.len()).unwrap_or(u32::MAX);
        } else {
            // In streaming per-function compilation only one full HirFunction
            // is live and is lowered/dropped immediately; skip shrink_to_fit
            // realloc churn on normal-sized functions while still trimming
            // unusually large ones.
            if self.hir.blocks.len() > 256 || self.hir.arg_pool.len() > 4096 {
                self.hir.release_growth();
            }
            self.hir.sync_live_counts();
        }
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
    pub(in crate::engine::compiler) fn is_summary(&self) -> bool {
        self.parse_mode == ParseMode::Summary
    }

    #[inline]
    pub(in crate::engine::compiler) fn is_single_function(&self) -> bool {
        self.parse_mode == ParseMode::SingleFunction
    }

    #[inline]
    pub(in crate::engine::compiler) fn current_op_len(&self) -> usize {
        if self.is_summary() {
            self.current_ir().context.summary_op_len
        } else {
            let bb = self.current_block();
            self.current_ir().hir.blocks[bb.index()].ops.len()
        }
    }

    pub(in crate::engine::compiler) fn next_skipped_child(
        &mut self,
    ) -> Result<(FunctionId, Option<LexerCheckpoint>), Error> {
        let skip = self
            .single_skip
            .as_mut()
            .ok_or_else(|| Error::internal("SingleFunction parser has no skip state"))?;
        let entry = skip
            .direct_children
            .get(skip.next_child)
            .copied()
            .ok_or_else(|| Error::internal("SingleFunction direct child cursor exhausted"))?;
        skip.next_child += 1;
        Ok(entry)
    }

    pub(in crate::engine::compiler) fn next_skipped_class_init(
        &mut self,
    ) -> Result<LexerCheckpoint, Error> {
        let skip = self
            .single_skip
            .as_mut()
            .ok_or_else(|| Error::internal("SingleFunction parser has no skip state"))?;
        let cp = skip
            .skipped_class_inits
            .get(skip.next_class_init)
            .copied()
            .ok_or_else(|| Error::internal("SingleFunction class-init skip cursor exhausted"))?;
        skip.next_class_init += 1;
        Ok(cp)
    }

    pub(in crate::engine::compiler) fn record_direct_child(
        &mut self,
        parent: FunctionId,
        child: FunctionId,
    ) {
        if self.is_summary()
            && let Some(outline) = self.functions[parent].hir.outline.as_deref_mut()
        {
            outline.direct_children.push(child);
        }
    }

    pub(in crate::engine::compiler) fn record_skipped_class_init(
        &mut self,
        parent: FunctionId,
        resume: LexerCheckpoint,
    ) {
        if self.is_summary()
            && let Some(outline) = self.functions[parent].hir.outline.as_deref_mut()
        {
            outline.skipped_class_inits.push(resume);
        }
    }

    pub(in crate::engine::compiler) fn record_child_inferred_name(
        &mut self,
        child: FunctionId,
        name: Option<JsString>,
    ) {
        if self.is_summary()
            && let Some(outline) = self.functions[child].hir.outline.as_deref_mut()
        {
            outline.record_inferred_name(name);
        }
    }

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
        if self.is_summary() {
            let f = self.current_ir_mut();
            let id = BlockId(f.context.summary_block_count);
            f.context.summary_block_count += 1;
            return id;
        }
        let region = self.current_region();
        self.current_ir_mut().hir.alloc_block(region)
    }

    /// Allocate a new block in an explicit region.
    #[inline]
    pub(in crate::engine::compiler) fn alloc_block_in(&mut self, region: RegionId) -> BlockId {
        if self.is_summary() {
            let f = self.current_ir_mut();
            let id = BlockId(f.context.summary_block_count);
            f.context.summary_block_count += 1;
            return id;
        }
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
        let is_summary = self.is_summary();
        let f = self.current_ir_mut();
        if is_summary && f.context.current_block == BlockId::ENTRY {
            f.context.summary_entry_op_count = f
                .context
                .summary_entry_op_count
                .saturating_add(f.context.summary_op_len);
        }
        let region = if is_summary {
            RegionId::NONE
        } else {
            f.hir.blocks[block.index()].region
        };
        f.context.current_block = block;
        f.context.current_region = region;
        f.context.last_member_ref = None;
        f.context.last_ident_ref = None;
        f.context.last_optional_chain = None;
        if is_summary {
            f.context.summary_op_len = 0;
            f.context.summary_last_make_closure = None;
            f.context.summary_last_ident_ref_idx = None;
        }
    }

    /// If the current block is not terminated, emit `Goto { target, args }`.
    pub(in crate::engine::compiler) fn seal_with_goto(&mut self, target: BlockId, args: &[VReg]) {
        if self.is_summary() {
            return;
        }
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
        if self.is_summary() {
            return;
        }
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
        if self.is_summary() {
            return;
        }
        let f = self.current_ir_mut();
        let bb = f.context.current_block;
        let peak = f.context.compat_depth.saturating_add(extra);
        f.hir.record_compat_peak(bb, peak);
    }

    /// Pin `delta` logical stack slots for outer values popped out of
    /// `expr_stack` while parsing inner sub-expressions.
    #[inline]
    pub(in crate::engine::compiler) fn add_compat_depth(&mut self, delta: usize) {
        if delta == 0 || self.is_summary() {
            return;
        }
        let f = self.current_ir_mut();
        f.context.compat_depth = f.context.compat_depth.saturating_add(delta);
        let bb = f.context.current_block;
        let peak = f.context.compat_depth;
        f.hir.record_compat_peak(bb, peak);
    }

    /// Release `delta` logical stack slots previously pinned by
    /// `add_compat_depth`.
    #[inline]
    pub(in crate::engine::compiler) fn sub_compat_depth(&mut self, delta: usize) {
        if delta == 0 || self.is_summary() {
            return;
        }
        let f = self.current_ir_mut();
        f.context.compat_depth = f.context.compat_depth.saturating_sub(delta);
    }

    /// Push a computed `VReg` onto the parser's internal expression stack.
    #[inline]
    pub(in crate::engine::compiler) fn push_val(&mut self, val: VReg) {
        let is_summary = self.is_summary();
        let f = self.current_ir_mut();
        f.context.expr_stack.push(val);
        if !is_summary {
            f.context.compat_depth += 1;
            let bb = f.context.current_block;
            let peak = f.context.compat_depth;
            f.hir.record_compat_peak(bb, peak);
        }
    }

    /// Pop the top `VReg` from the parser's internal expression stack.
    #[inline]
    pub(in crate::engine::compiler) fn pop_val(&mut self) -> Result<VReg, Error> {
        let is_summary = self.is_summary();
        let f = self.current_ir_mut();
        let val = f
            .context
            .expr_stack
            .pop()
            .ok_or_else(|| Error::internal("parser expression stack underflow"))?;
        if !is_summary {
            f.context.compat_depth = f.context.compat_depth.saturating_sub(1);
        }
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
        let is_summary = self.is_summary();
        let f = self.current_ir_mut();
        let dst = f.hir.fresh_vreg();
        if is_summary {
            match op {
                HirOp::EvalCall { .. } | HirOp::EvalCallSpread { .. } => {
                    f.hir.has_direct_eval = true;
                    f.context.summary_last_make_closure = None;
                }
                HirOp::NewTarget | HirOp::This | HirOp::ActiveFunction | HirOp::HomeObject => {
                    if let Some(outline) = f.hir.outline.as_deref_mut() {
                        outline.has_new_target |= matches!(op, HirOp::NewTarget);
                        outline.has_pseudo_ops = true;
                    }
                    f.context.summary_last_make_closure = None;
                }
                HirOp::Await(_) => {
                    if let Some(outline) = f.hir.outline.as_deref_mut() {
                        outline.has_await = true;
                    }
                    f.context.summary_last_make_closure = None;
                }
                HirOp::ImportMeta { .. } => {
                    if let Some(outline) = f.hir.outline.as_deref_mut() {
                        outline.summary_refs.push(SummaryRef::ImportMeta);
                    }
                    f.context.summary_last_make_closure = None;
                }
                HirOp::MakeClosure(cid) => {
                    f.context.summary_last_make_closure =
                        f.context
                            .summary_last_child
                            .and_then(|(last_cid, child_id)| {
                                (last_cid == cid).then_some((dst, child_id))
                            });
                }
                _ => {
                    f.context.summary_last_make_closure = None;
                }
            }
            let idx = f.context.summary_op_len;
            f.context.summary_op_len += 1;
            return (idx, dst);
        }
        if matches!(op, HirOp::EvalCall { .. } | HirOp::EvalCallSpread { .. }) {
            f.hir.has_direct_eval = true;
        }
        let bb = f.context.current_block;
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
        if self.is_summary() {
            let f = self.current_ir_mut();
            f.context.summary_last_make_closure = None;
            let idx = f.context.summary_op_len;
            f.context.summary_op_len += 1;
            return idx;
        }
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

    #[inline]
    pub(in crate::engine::compiler) fn reserve_summary_constant(&mut self) -> Result<u32, Error> {
        let f = self.current_ir_mut();
        let id = f.context.summary_const_count;
        f.context.summary_const_count = id
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::JsInternal, "too many constants"))?;
        Ok(id)
    }

    pub(in crate::engine::compiler) fn add_constant(
        &mut self,
        constant: HirConstant,
    ) -> Result<u32, Error> {
        if self.is_summary() {
            let f = self.current_ir_mut();
            let id = f.context.summary_const_count;
            f.context.summary_const_count = id
                .checked_add(1)
                .ok_or_else(|| Error::new(ErrorKind::JsInternal, "too many constants"))?;
            match constant {
                HirConstant::Primitive(Value::String(s)) => {
                    f.context.summary_last_string = Some((id, s));
                }
                HirConstant::Child(child_id) => {
                    f.context.summary_last_child = Some((id, child_id));
                }
                _ => {}
            }
            return Ok(id);
        }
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
        if self.is_summary() {
            if matches!(definition, AnonymousFunctionDefinition::Function) {
                let maybe_inferred = {
                    let ctx = &self.current_ir().context;
                    match (ctx.summary_last_make_closure, &ctx.summary_last_string) {
                        (Some((mc_vreg, child_id)), Some((cid, s)))
                            if mc_vreg == func && *cid == name_const =>
                        {
                            Some((child_id, s.clone()))
                        }
                        _ => None,
                    }
                };
                if let Some((child_id, name)) = maybe_inferred {
                    let is_anon = self.functions[child_id]
                        .function_name
                        .is_none_or(|nid| self.names.name(nid).is_empty());
                    if is_anon {
                        self.record_child_inferred_name(child_id, Some(name));
                    }
                }
            }
            self.emit_void_at(
                HirOp::SetName {
                    func,
                    name: name_const,
                },
                None,
            );
            return Ok(());
        }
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
        if self.is_summary() {
            self.emit_void_at(HirOp::SetNameComputed { func, key }, None);
            return Ok(());
        }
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
        let produces_value = matches!(
            access,
            IdentAccess::Get
                | IdentAccess::GetOrUndefined
                | IdentAccess::Delete
                | IdentAccess::PrepareRef
        );
        if self.is_summary() {
            let bb = self.current_block();
            let (op_idx, dst) = if produces_value {
                self.emit_val_op_at(HirOp::UnresolvedIdent(0), site)
            } else {
                (
                    self.emit_void_at(HirOp::UnresolvedIdent(0), site),
                    VReg::NONE,
                )
            };
            let f = self.current_ir_mut();
            if let Some(outline) = f.hir.outline.as_deref_mut() {
                let ref_idx = outline.summary_refs.len();
                outline.summary_refs.push(SummaryRef::Ident {
                    scope,
                    name,
                    span,
                    access,
                });
                f.context.summary_last_ident_ref_idx = Some((bb, op_idx, ref_idx));
            }
            return Ok((op_idx, dst));
        }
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
        let produces_value = matches!(access, PrivateAccess::Get | PrivateAccess::In);
        if self.is_summary() {
            let f = self.current_ir_mut();
            if let Some(outline) = f.hir.outline.as_deref_mut() {
                outline.summary_refs.push(SummaryRef::Private {
                    scope,
                    name,
                    access,
                });
            }
            return if produces_value {
                Ok(self.emit_val_op_at(HirOp::UnresolvedPrivate(0), site))
            } else {
                let op_idx = self.emit_void_at(HirOp::UnresolvedPrivate(0), site);
                Ok((op_idx, VReg::NONE))
            };
        }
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
