//! Compact per-function outlines for streaming per-function HIR generation
//! and release.
//!
//! Pass 1 (`ParseMode::Summary`) parses the full source to validate all syntax
//! and early errors, construct scopes/bindings/module tables, and record one
//! [`FunctionOutline`] per function with zero `HirBlock`s / `HirInsn`s.
//! After cross-function summary resolution, Pass 2 (`ParseMode::SingleFunction`)
//! materializes, resolves, verifies, lowers, and immediately drops one full
//! [`HirFunction`] at a time.

use crate::engine::compiler::arrow::ArrowHead;
use crate::engine::compiler::function::FunctionDefinitionOptions;
use crate::engine::compiler::hir::{
    ExecutionKind, FunctionId, IdentAccess, PrivateAccess, SuperCapabilities,
};
use crate::engine::compiler::lexer::{LexContext, LexicalGoal, Position, Span};
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::NameId;
use crate::engine::compiler::parser::context::InMode;
use crate::engine::value::JsString;

/// O(1) exact lexer/parser cursor snapshot enabling jumping directly to a
/// function's entry or resuming immediately after a skipped child body.
#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) struct LexerCheckpoint {
    pub(in crate::engine::compiler) token_start: Position,
    pub(in crate::engine::compiler) token_lex_context: LexContext,
    pub(in crate::engine::compiler) token_goal: LexicalGoal,
    pub(in crate::engine::compiler) future_lex_context: LexContext,
    pub(in crate::engine::compiler) line_terminator_before: bool,
    pub(in crate::engine::compiler) previous_end: Option<usize>,
}

/// Compact unresolved cross-function reference captured during Pass 1
/// (`ParseMode::Summary`) and released immediately after summary resolution.
#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) enum SummaryRef {
    Ident {
        scope: ScopeId,
        name: NameId,
        span: Span,
        access: IdentAccess,
    },
    ImportMeta,
    Private {
        scope: ScopeId,
        name: NameId,
        access: PrivateAccess,
    },
}

/// One element belonging to a synthesized class field / static initializer.
#[derive(Clone, Debug)]
pub(in crate::engine::compiler) enum ClassInitItem {
    PublicFixed {
        value: JsString,
        init: Option<LexerCheckpoint>,
        span: Span,
    },
    PublicComputed {
        hidden_name: NameId,
        init: Option<LexerCheckpoint>,
        span: Span,
    },
    PrivateField {
        name: NameId,
        init: Option<LexerCheckpoint>,
        span: Span,
    },
    StaticBlock {
        child: FunctionId,
    },
}

/// How Pass 2 (`ParseMode::SingleFunction`) materializes one function's HIR.
#[derive(Clone, Debug)]
pub(in crate::engine::compiler) enum FunctionBodyKind {
    Root {
        is_module: bool,
        strict: bool,
        entry: LexerCheckpoint,
    },
    Function {
        entry: LexerCheckpoint,
        options: FunctionDefinitionOptions,
        function_span: Span,
        function_name: Option<(NameId, Span)>,
        parent_context: LexContext,
        parent_strict: bool,
    },
    Arrow {
        entry: LexerCheckpoint,
        head: ArrowHead,
        function_span: Span,
        parent_context: LexContext,
        parent_strict: bool,
        parent_execution_kind: ExecutionKind,
        parent_is_class_static_block: bool,
        execution_kind: ExecutionKind,
        arguments_forbidden: bool,
        super_capabilities: SuperCapabilities,
        new_target_allowed: bool,
        in_mode: InMode,
    },
    StaticBlock {
        entry: LexerCheckpoint,
        span: Span,
        parent_context: LexContext,
    },
    ClassInitializer {
        is_static: bool,
        items: Vec<ClassInitItem>,
    },
    DefaultClassCtor {
        derived: bool,
    },
}

/// Compact per-function outline retained between Pass 1 (summary parse +
/// cross-function capture resolution) and Pass 2 (per-function HIR lowering).
#[derive(Debug)]
pub(in crate::engine::compiler) struct FunctionOutline {
    pub(in crate::engine::compiler) body_kind: FunctionBodyKind,
    /// Where the parent's `SingleFunction` pass resumes after skipping this child.
    pub(in crate::engine::compiler) resume_checkpoint: Option<LexerCheckpoint>,
    /// Direct child functions in exact parse encounter order.
    pub(in crate::engine::compiler) direct_children: Vec<FunctionId>,
    /// Resume checkpoints for class field `= expr` initializers and static
    /// blocks skipped while materializing this function's own body.
    pub(in crate::engine::compiler) skipped_class_inits: Vec<LexerCheckpoint>,
    /// Statically inferred name from parent `SetName` / `DefineMethod`, if any.
    pub(in crate::engine::compiler) inferred_name: Option<JsString>,
    /// True once parent `MakeClosure` inferred names disagreed (clears inference).
    pub(in crate::engine::compiler) inferred_name_conflict: bool,
    /// Compact unresolved references collected during Pass 1 and cleared right
    /// after cross-function summary resolution.
    pub(in crate::engine::compiler) summary_refs: Vec<SummaryRef>,
    /// Whether Pass 1 saw `HirOp::NewTarget` in this function.
    pub(in crate::engine::compiler) has_new_target: bool,
    /// Whether Pass 1 saw `HirOp::Await` in this function (for module TLA).
    pub(in crate::engine::compiler) has_await: bool,
    /// Number of `locals` owned by this function immediately after Pass 1 parse
    /// (before cross-function resolution lazily appends pseudo/arguments/name locals).
    pub(in crate::engine::compiler) parsed_local_count: usize,
    /// Number of `bindings` owned by this function immediately after Pass 1 parse.
    pub(in crate::engine::compiler) parsed_binding_count: usize,
    /// Number of `constants` seeded on the skeleton during cross-function resolution.
    pub(in crate::engine::compiler) resolution_constant_count: usize,
}

impl FunctionOutline {
    pub(in crate::engine::compiler) fn new(body_kind: FunctionBodyKind) -> Self {
        Self {
            body_kind,
            resume_checkpoint: None,
            direct_children: Vec::new(),
            skipped_class_inits: Vec::new(),
            inferred_name: None,
            inferred_name_conflict: false,
            summary_refs: Vec::new(),
            has_new_target: false,
            has_await: false,
            parsed_local_count: 0,
            parsed_binding_count: 0,
            resolution_constant_count: 0,
        }
    }

    pub(in crate::engine::compiler) fn record_inferred_name(&mut self, name: Option<JsString>) {
        if self.inferred_name_conflict {
            return;
        }
        match (&self.inferred_name, name) {
            (None, Some(n)) => self.inferred_name = Some(n),
            (Some(existing), Some(n)) if *existing != n => {
                self.inferred_name = None;
                self.inferred_name_conflict = true;
            }
            (Some(_), None) => {
                self.inferred_name = None;
                self.inferred_name_conflict = true;
            }
            _ => {}
        }
    }
}

/// Snapshot of live and peak full-HIR allocations observed via RAII tracking
/// across a compilation (test/diagnostic instrumentation).
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HirLifecycleSnapshot {
    pub(crate) live_functions: usize,
    pub(crate) live_blocks: usize,
    pub(crate) live_insns: usize,
    pub(crate) peak_live_functions: usize,
    pub(crate) peak_live_blocks: usize,
    pub(crate) peak_live_insns: usize,
    pub(crate) total_materialized_functions: usize,
    pub(crate) total_materialized_blocks: usize,
    pub(crate) total_materialized_insns: usize,
}

#[cfg(test)]
pub(crate) mod lifecycle {
    use super::HirLifecycleSnapshot;
    use std::cell::Cell;

    thread_local! {
        static ACTIVE: Cell<bool> = const { Cell::new(false) };
        static SNAPSHOT: Cell<HirLifecycleSnapshot> = const { Cell::new(HirLifecycleSnapshot {
            live_functions: 0,
            live_blocks: 0,
            live_insns: 0,
            peak_live_functions: 0,
            peak_live_blocks: 0,
            peak_live_insns: 0,
            total_materialized_functions: 0,
            total_materialized_blocks: 0,
            total_materialized_insns: 0,
        }) };
    }

    /// Run `f` while tracking live and peak full [`HirFunction`], [`HirBlock`],
    /// and [`HirInsn`] counts across the real production compile pipeline.
    pub(crate) fn track<R>(f: impl FnOnce() -> R) -> (R, HirLifecycleSnapshot) {
        let prev_active = ACTIVE.replace(true);
        let prev_snap = SNAPSHOT.replace(HirLifecycleSnapshot::default());
        struct Restore(bool, HirLifecycleSnapshot);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.set(self.0);
                SNAPSHOT.set(self.1);
            }
        }
        let guard = Restore(prev_active, prev_snap);
        let result = f();
        let snap = SNAPSHOT.get();
        drop(guard);
        (result, snap)
    }

    #[inline]
    pub(in crate::engine::compiler) fn on_function_create(blocks: usize, insns: usize) -> bool {
        if !ACTIVE.get() {
            return false;
        }
        let mut s = SNAPSHOT.get();
        s.live_functions += 1;
        s.live_blocks += blocks;
        s.live_insns += insns;
        s.total_materialized_functions += 1;
        s.total_materialized_blocks += blocks;
        s.total_materialized_insns += insns;
        if s.live_functions > s.peak_live_functions {
            s.peak_live_functions = s.live_functions;
        }
        if s.live_blocks > s.peak_live_blocks {
            s.peak_live_blocks = s.live_blocks;
        }
        if s.live_insns > s.peak_live_insns {
            s.peak_live_insns = s.live_insns;
        }
        SNAPSHOT.set(s);
        true
    }

    #[inline]
    pub(in crate::engine::compiler) fn on_function_sync(
        old_blocks: usize,
        old_insns: usize,
        new_blocks: usize,
        new_insns: usize,
    ) {
        if !ACTIVE.get() {
            return;
        }
        let mut s = SNAPSHOT.get();
        s.live_blocks = s.live_blocks.saturating_sub(old_blocks) + new_blocks;
        s.live_insns = s.live_insns.saturating_sub(old_insns) + new_insns;
        if new_blocks > old_blocks {
            s.total_materialized_blocks += new_blocks - old_blocks;
        }
        if new_insns > old_insns {
            s.total_materialized_insns += new_insns - old_insns;
        }
        if s.live_blocks > s.peak_live_blocks {
            s.peak_live_blocks = s.live_blocks;
        }
        if s.live_insns > s.peak_live_insns {
            s.peak_live_insns = s.live_insns;
        }
        SNAPSHOT.set(s);
    }

    #[inline]
    pub(in crate::engine::compiler) fn on_function_drop(blocks: usize, insns: usize) {
        if !ACTIVE.get() {
            return;
        }
        let mut s = SNAPSHOT.get();
        s.live_functions = s.live_functions.saturating_sub(1);
        s.live_blocks = s.live_blocks.saturating_sub(blocks);
        s.live_insns = s.live_insns.saturating_sub(insns);
        SNAPSHOT.set(s);
    }
}
