//! Temporary parse state discarded as soon as a function body finishes parsing.

use std::cell::RefCell;

use crate::engine::api::error::Error;
use crate::engine::compiler::EvalCompileContext;
use crate::engine::compiler::hir::outline::CachedRegExp;
use crate::engine::compiler::hir::{
    BlockId, FunctionId, IterVar, LexerCheckpoint, RegionId, RetVar, VReg,
};
use crate::engine::compiler::lexer::{LexContext, Lexer, LexicalGoal, Span, Token};
use crate::engine::compiler::model::bindings::BindingId;
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::module;
use crate::engine::compiler::names::{NameId, NameTable};
use crate::engine::compiler::optional_chain::FinalizedOptionalChain;
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::lookahead::LookaheadCache;
use crate::engine::value::JsString;
use crate::source::SourceOffset;

/// Parser execution mode for single-pass Full vs streaming per-function HIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum ParseMode {
    /// Parse all functions into full HIR blocks in a single pass (used for
    /// budget-eligible ordinary scripts and test helpers).
    Full,
    /// Pass 1: parse full source for syntax/early errors, scopes/bindings,
    /// cross-function summaries, and checkpoints with zero `HirBlock`/`HirInsn`.
    Summary,
    /// Pass 2: materialize one function's full HIR, skipping direct children
    /// in O(1) via pre-recorded checkpoints.
    SingleFunction,
}

/// Cursor over a single function's direct children and skipped class
/// initializers during Pass 2 (`ParseMode::SingleFunction`).
#[derive(Debug)]
pub(in crate::engine::compiler) struct SingleFunctionSkipState {
    /// `(child_id, resume_checkpoint)` in exact parse encounter order.
    pub(in crate::engine::compiler) direct_children: Vec<(FunctionId, Option<LexerCheckpoint>)>,
    pub(in crate::engine::compiler) next_child: usize,
    /// Resume checkpoints for class field initializers and static blocks
    /// skipped inside this function's class bodies.
    pub(in crate::engine::compiler) skipped_class_inits: Vec<LexerCheckpoint>,
    pub(in crate::engine::compiler) next_class_init: usize,
    /// Pre-computed `new.target` allowance for arrow functions (since Pass 2
    /// does not keep enclosing `FunctionBuilder`s in `self.functions`).
    pub(in crate::engine::compiler) new_target_allowed: Option<bool>,
    /// Per-function Pass-1 compiled RegExps consumed in Pass 2 (reversed for O(1) pop).
    pub(in crate::engine::compiler) cached_regexps: Vec<CachedRegExp>,
}

/// Tail member read eligible for promotion to method call, assignment,
/// compound assignment, update, or `delete`.
#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) struct PendingMemberRef {
    pub(in crate::engine::compiler) block: BlockId,
    pub(in crate::engine::compiler) insn_index: usize,
    pub(in crate::engine::compiler) result: VReg,
    pub(in crate::engine::compiler) kind: MemberReference,
}

/// Tail identifier read eligible for promotion to assignment, compound
/// assignment, update, `typeof`, or `delete`.
#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) struct PendingIdentRef {
    pub(in crate::engine::compiler) block: BlockId,
    pub(in crate::engine::compiler) insn_index: usize,
    pub(in crate::engine::compiler) result: VReg,
    pub(in crate::engine::compiler) name: NameId,
    pub(in crate::engine::compiler) span: Span,
    pub(in crate::engine::compiler) scope: ScopeId,
}

#[derive(Debug)]
pub(in crate::engine::compiler) struct FunctionParseContext {
    pub(in crate::engine::compiler) current_block: BlockId,
    pub(in crate::engine::compiler) current_region: RegionId,
    /// Parser-internal expression value stack (`VReg`s of pending sub-expressions).
    pub(in crate::engine::compiler) expr_stack: Vec<VReg>,
    /// QuickJS-compatible logical stack depth for `JS_STACK_SIZE_MAX` parity.
    pub(in crate::engine::compiler) compat_depth: usize,
    pub(in crate::engine::compiler) last_member_ref: Option<PendingMemberRef>,
    pub(in crate::engine::compiler) last_ident_ref: Option<PendingIdentRef>,
    pub(in crate::engine::compiler) last_optional_chain: Option<FinalizedOptionalChain>,
    pub(in crate::engine::compiler) break_controls: Vec<BreakControlContext>,
    pub(in crate::engine::compiler) current_scope: ScopeId,
    /// YieldExpression is disabled while generator formal initializers parse
    /// and becomes active only after the InitialYield boundary is installed.
    pub(in crate::engine::compiler) in_function_body: bool,
    pub(in crate::engine::compiler) free_iter_vars: Vec<IterVar>,
    pub(in crate::engine::compiler) free_ret_vars: Vec<RetVar>,
    /// Virtual op counter inside the current block during `ParseMode::Summary`.
    pub(in crate::engine::compiler) summary_op_len: usize,
    /// Accumulated ops emitted into `BlockId::ENTRY` during `ParseMode::Summary`.
    pub(in crate::engine::compiler) summary_entry_op_count: usize,
    /// Virtual block counter during `ParseMode::Summary`.
    pub(in crate::engine::compiler) summary_block_count: u32,
    /// Virtual constant counter during `ParseMode::Summary`.
    pub(in crate::engine::compiler) summary_const_count: u32,
    /// Last string constant created in `ParseMode::Summary` (for `inferred_name`).
    pub(in crate::engine::compiler) summary_last_string: Option<(u32, JsString)>,
    /// Last `HirConstant::Child` added in `ParseMode::Summary` (for `inferred_name`).
    pub(in crate::engine::compiler) summary_last_child: Option<(u32, FunctionId)>,
    /// Last `MakeClosure` emitted in `ParseMode::Summary` (for `inferred_name`).
    pub(in crate::engine::compiler) summary_last_make_closure: Option<(VReg, FunctionId)>,
    /// Index in `outline.summary_refs` of the most recent `UnresolvedIdent` in `Summary` mode.
    pub(in crate::engine::compiler) summary_last_ident_ref_idx: Option<(BlockId, usize, usize)>,
}

impl FunctionParseContext {
    pub(super) fn new(body_scope: ScopeId) -> Self {
        Self {
            current_block: BlockId::ENTRY,
            current_region: RegionId::NONE,
            expr_stack: Vec::new(),
            compat_depth: 0,
            last_member_ref: None,
            last_ident_ref: None,
            last_optional_chain: None,
            break_controls: Vec::new(),
            current_scope: body_scope,
            in_function_body: false,
            free_iter_vars: Vec::new(),
            free_ret_vars: Vec::new(),
            summary_op_len: 0,
            summary_entry_op_count: 0,
            summary_block_count: 1,
            summary_const_count: 0,
            summary_last_string: None,
            summary_last_child: None,
            summary_last_make_closure: None,
            summary_last_ident_ref_idx: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum StatementCompletion {
    Eval,
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum StatementPosition {
    ProgramBody,
    FunctionBody,
    NestedList,
    AnnexBIfArm,
    AnnexBLabelBody,
    Single,
}

impl StatementPosition {
    pub(in crate::engine::compiler) const fn allows_other_declaration(self) -> bool {
        matches!(
            self,
            Self::ProgramBody | Self::FunctionBody | Self::NestedList
        )
    }

    pub(in crate::engine::compiler) const fn allows_labelled_annex_b(self) -> bool {
        matches!(
            self,
            Self::ProgramBody | Self::FunctionBody | Self::NestedList | Self::AnnexBLabelBody
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum MemberReference {
    Field {
        obj: VReg,
        key: u32,
        site: SourceOffset,
    },
    Computed {
        obj: VReg,
        key: VReg,
        site: SourceOffset,
    },
    Super {
        recv: VReg,
        base: VReg,
        key: VReg,
        site: SourceOffset,
    },
    Private {
        obj: VReg,
        name: NameId,
        span: Span,
        scope: ScopeId,
        site: SourceOffset,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct IdentifierReference {
    pub(in crate::engine::compiler) name: NameId,
    pub(in crate::engine::compiler) span: Span,
    pub(in crate::engine::compiler) scope: ScopeId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum LogicalAssignment {
    And,
    Or,
    Nullish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum PowerMode {
    Allowed,
    Forbidden,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum InMode {
    Allow,
    Disallow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum ForHeadDelimiter {
    Parenthesis,
    Bracket,
    Brace,
    Template,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum ForIterationKind {
    In,
    Of,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum ForAssignmentDeclaration {
    Assignment,
    Var,
    Lexical,
}

#[derive(Clone, Debug)]
pub(in crate::engine::compiler) struct ForAssignmentTargetInfo {
    pub(in crate::engine::compiler) declaration: ForAssignmentDeclaration,
    pub(in crate::engine::compiler) var_initializer: Option<IdentifierReference>,
    pub(in crate::engine::compiler) is_destructuring: bool,
}

/// Active breakable / unwindable control region during parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum BreakControlKind {
    RegularStatement,
    Loop,
    DestructuringIterator,
    ForOfAssignmentFragment,
    ForOf,
    ForIn,
    Switch,
    TryFinally,
    FinallyBody,
}

#[derive(Debug)]
pub(in crate::engine::compiler) struct BreakControlContext {
    pub(in crate::engine::compiler) kind: BreakControlKind,
    pub(in crate::engine::compiler) label_name: Option<String>,
    pub(in crate::engine::compiler) scope: ScopeId,
    /// Active HIR exception/iterator region *outside* this control.
    pub(in crate::engine::compiler) outer_region: RegionId,
    /// Pre-allocated break target block (or `BlockId::NONE` for non-breakable controls).
    pub(in crate::engine::compiler) break_block: BlockId,
    /// Pre-allocated continue target block (or `BlockId::NONE`).
    pub(in crate::engine::compiler) continue_block: BlockId,
    /// Iterator record owned by `ForOf` / `DestructuringIterator` / `ForOfAssignmentFragment`.
    pub(in crate::engine::compiler) iter_var: Option<IterVar>,
    /// `finally` block + `ret_var` owned by `TryFinally`.
    pub(in crate::engine::compiler) finally_target: Option<(BlockId, RetVar)>,
    /// Whether this `TryFinally` actually has a `finally` body (if not, `Gosub` is skipped!).
    pub(in crate::engine::compiler) has_finally: bool,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) struct PreparedScopedFunction {
    pub(in crate::engine::compiler) binding: BindingId,
    pub(in crate::engine::compiler) create_annex_binding: bool,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) enum AnonymousFunctionDefinition {
    Function,
    Class {
        owner: FunctionId,
        /// Insertion point immediately before the static initializer closure.
        static_initializer_start: Option<(BlockId, usize, VReg)>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum ModuleDeclarationExport {
    None,
    Named,
    Default,
}

pub(in crate::engine::compiler) struct Parser<'source> {
    pub(in crate::engine::compiler) lexer: Lexer<'source>,
    pub(in crate::engine::compiler) names: NameTable,
    pub(in crate::engine::compiler) token: Token<'source>,
    pub(in crate::engine::compiler) token_context: (LexContext, LexicalGoal),
    pub(in crate::engine::compiler) previous_end: Option<usize>,
    pub(in crate::engine::compiler) current_function: FunctionId,
    pub(in crate::engine::compiler) in_mode: InMode,
    pub(in crate::engine::compiler) functions: Vec<FunctionBuilder>,
    pub(in crate::engine::compiler) module: Option<module::IrModule>,
    pub(in crate::engine::compiler) in_module: bool,
    pub(in crate::engine::compiler) parse_mode: ParseMode,
    pub(in crate::engine::compiler) single_skip: Option<SingleFunctionSkipState>,
    pub(in crate::engine::compiler) module_declaration_export: ModuleDeclarationExport,
    pub(in crate::engine::compiler) module_declaration_export_target: Option<(FunctionId, ScopeId)>,
    pub(in crate::engine::compiler) anonymous_function_definition:
        Option<AnonymousFunctionDefinition>,
    pub(in crate::engine::compiler) pending_unsupported: Option<Error>,
    pub(in crate::engine::compiler) lookahead: RefCell<LookaheadCache<'source>>,
    pub(in crate::engine::compiler) stack_guard:
        crate::engine::compiler::stack_guard::ParserStackGuard,
}

pub(in crate::engine::compiler) enum RootCompileContext {
    Script,
    Module,
    Eval(EvalCompileContext),
}
