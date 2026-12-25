//! Register-based High-level Intermediate Representation (HIR) for Oxide.
//!
//! Each parsed function builds a [`HirFunction`] whose computed values are
//! single-assignment virtual registers ([`VReg`]) and whose mutable bindings
//! keep explicit identities. After child-first identifier resolution and
//! parent summary construction, the backend lowers and drops one
//! [`HirFunction`] at a time directly into `oxide_core::CodeUnit`.

pub(in crate::engine::compiler) mod op;
pub(in crate::engine::compiler) mod outline;
pub(in crate::engine::compiler) mod ssa;
pub(in crate::engine::compiler) mod verify;

pub(in crate::engine::compiler) use op::{
    BinaryOp, BlockId, ClassDefOp, CmpOp, DefineMethodKind, HirColdOps, HirInsn, HirOp, HirRegion,
    HirRegionKind, HirTerminator, IdentAccess, IterVar, MethodDefComputedOp, MethodDefOp,
    PrivateAccess, PrivateSource, RegionId, RetVar, SuperPutOp, UnaryOp, UnresolvedIdentOp,
    UnresolvedPrivateOp, VReg, VRegRange,
};
pub(in crate::engine::compiler) use outline::{
    ClassInitItem, FunctionBodyKind, FunctionOutline, LexerCheckpoint, SummaryRef,
};

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::bindings::{
    BindingId, BindingKind, BindingStorage, IrBinding, IrGlobalDeclaration, IrHoistedFunction,
    IrScopedFunction, ResolvedBinding, SyntheticLocal, SyntheticLocalKind,
};
use crate::engine::compiler::model::scope::{IrScope, ScopeId, ScopeKind};
use crate::engine::compiler::module;
use crate::engine::compiler::names::{NameId, NameTable};
use crate::engine::compiler::pseudo_binding::{ACTIVE_FUNCTION_LOCAL_NAME, THIS_LOCAL_NAME};
use crate::engine::compiler::{EVAL_RET_LOCAL_NAME, MAX_LOCAL_VARIABLES};
use crate::engine::value::{JsString, PrimitiveValue as Value};
use crate::source::SourceOffset;
use crate::source::text::SourceText;
use oxide_core::FxHashMap;
use std::ops::Range;
use std::rc::Rc;

pub(in crate::engine::compiler) type FunctionId = usize;

/// Runtime-wide debug retention policy (`DebugInfoMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DebugInfoMode {
    /// Keep filename, PC positions and exact authored function source.
    #[default]
    Full,
    /// Keep filename and PC positions but omit authored function source.
    StripSource,
    /// Omit function source and location metadata from the bytecode payload.
    StripDebug,
}

/// Eval kind of a synthetic eval root.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EvalKind {
    #[default]
    None,
    #[allow(dead_code)]
    Direct,
    Indirect,
}

/// Callable execution kind (orthogonal to constructor protocol).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ExecutionKind {
    #[default]
    Normal,
    Generator,
    Async,
    AsyncGenerator,
}

/// Base/derived constructor protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ConstructorKind {
    #[default]
    None,
    Base,
    Derived,
}

/// Synthetic class-element initializer role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClassInitializerKind {
    InstanceFields,
    StaticElements,
    StaticBlock,
}

/// Source of one closure capture slot on a child function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClosureSource {
    ParentLocal(u16),
    ParentArgument(u16),
    ParentClosure(u16),
    GlobalDeclaration,
    Global,
    ParentGlobal(u16),
    ModuleDeclaration,
    ModuleImport,
    ModuleImportCollision,
    ModuleImportMeta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClosureVariableName {
    None,
    Constant(u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClosureVariableKind {
    #[default]
    Normal,
    ModuleImportView,
    FunctionName,
    GlobalFunction,
    PrivateField,
    PrivateMethod,
    PrivateGetter,
    PrivateSetter,
    PrivateGetterSetter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClosureVariable {
    pub source: ClosureSource,
    pub name: ClosureVariableName,
    pub is_lexical: bool,
    pub is_const: bool,
    pub kind: ClosureVariableKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) struct ParentLink {
    pub(in crate::engine::compiler) function: FunctionId,
    pub(in crate::engine::compiler) definition_scope: ScopeId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum FunctionKind {
    Script,
    Module,
    Eval(EvalKind),
    Ordinary,
    Method,
    Arrow,
}

#[derive(Debug)]
pub(in crate::engine::compiler) enum HirConstant {
    Primitive(Value),
    AtomString(JsString),
    RegExp {
        pattern: JsString,
        program: Rc<oxide_regexp::CompiledRegExp>,
    },
    TemplateObject(Box<TemplateSite>),
    Child(FunctionId),
}

#[derive(Debug, Default)]
pub(in crate::engine::compiler) struct TemplateSite {
    pub(in crate::engine::compiler) cooked: Vec<Option<JsString>>,
    pub(in crate::engine::compiler) raw: Vec<JsString>,
}

#[derive(Clone, Debug)]
pub(in crate::engine::compiler) struct FunctionSourceInfo {
    pub(in crate::engine::compiler) span: Span,
    pub(in crate::engine::compiler) definition: SourceOffset,
    pub(in crate::engine::compiler) range: Option<Range<SourceOffset>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::engine::compiler) struct SuperCapabilities {
    pub(in crate::engine::compiler) super_call_allowed: bool,
    pub(in crate::engine::compiler) super_allowed: bool,
}

impl SuperCapabilities {
    pub(in crate::engine::compiler) const NONE: Self = Self {
        super_call_allowed: false,
        super_allowed: false,
    };
    pub(in crate::engine::compiler) const PROPERTY: Self = Self {
        super_call_allowed: false,
        super_allowed: true,
    };
    pub(in crate::engine::compiler) const CALL_AND_PROPERTY: Self = Self {
        super_call_allowed: true,
        super_allowed: true,
    };

    pub(in crate::engine::compiler) fn validated(self) -> Result<Self, Error> {
        if self.super_call_allowed && !self.super_allowed {
            return Err(Error::internal(
                "function permits super() without SuperProperty",
            ));
        }
        Ok(self)
    }
}

#[derive(Clone, Debug)]
pub(in crate::engine::compiler) struct FunctionHirOptions {
    pub(in crate::engine::compiler) function_name: Option<NameId>,
    pub(in crate::engine::compiler) private_name_binding: bool,
    pub(in crate::engine::compiler) class_constructor: bool,
    pub(in crate::engine::compiler) derived_class_constructor: bool,
    pub(in crate::engine::compiler) parameters: Vec<Option<NameId>>,
    pub(in crate::engine::compiler) defined_argument_count: usize,
    pub(in crate::engine::compiler) has_simple_parameter_list: bool,
    pub(in crate::engine::compiler) rest_parameter: Option<u16>,
    pub(in crate::engine::compiler) strict: bool,
    pub(in crate::engine::compiler) super_capabilities: SuperCapabilities,
}

#[derive(Debug)]
pub(in crate::engine::compiler) struct HirParameterPatternBinding {
    pub(in crate::engine::compiler) name: NameId,
    pub(in crate::engine::compiler) parameter_local: u16,
    pub(in crate::engine::compiler) body_local: Option<u16>,
    pub(in crate::engine::compiler) declaration_span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) enum ClosureKey {
    Source(ClosureSource),
    Named(ClosureSource, ClosureVariableName),
}

impl ClosureKey {
    pub(in crate::engine::compiler) fn of(variable: &ClosureVariable) -> Self {
        match variable.source {
            source @ (ClosureSource::Global | ClosureSource::GlobalDeclaration) => {
                Self::Named(source, variable.name)
            }
            source => Self::Source(source),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct FirstGlobalDeclarations {
    any: u32,
    normal: u32,
    lexical: u32,
}

impl FirstGlobalDeclarations {
    const NONE: u32 = u32::MAX;
}

/// One basic block in [`HirFunction`].
#[derive(Debug)]
pub(in crate::engine::compiler) struct HirBlock {
    pub(in crate::engine::compiler) params: Vec<VReg>,
    pub(in crate::engine::compiler) ops: Vec<HirInsn>,
    pub(in crate::engine::compiler) term: HirTerminator,
    pub(in crate::engine::compiler) term_site: u32,
    pub(in crate::engine::compiler) region: RegionId,
    /// QuickJS-compatible logical stack depth peak reached within this block.
    pub(in crate::engine::compiler) compat_stack_peak: u32,
}

impl HirBlock {
    pub(in crate::engine::compiler) fn new(region: RegionId) -> Self {
        Self {
            params: Vec::new(),
            ops: Vec::new(),
            term: HirTerminator::Unreachable,
            term_site: HirInsn::NO_SITE,
            region,
            compat_stack_peak: 0,
        }
    }

    pub(in crate::engine::compiler) fn is_terminated(&self) -> bool {
        !matches!(self.term, HirTerminator::Unreachable)
    }
}

/// Metadata for one authored or synthetic local slot, computed once for the
/// backend after resolution.
#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) struct LocalInfo {
    pub(in crate::engine::compiler) name: Option<NameId>,
    pub(in crate::engine::compiler) is_lexical: bool,
    pub(in crate::engine::compiler) is_parameter_initializer: bool,
    pub(in crate::engine::compiler) kind: ClosureVariableKind,
}

/// Compact summary passed top-down from a parent to its children before the
/// parent's full HIR is lowered (or dropped). Children never depend on the
/// parent's virtual-register allocation.
#[derive(Clone, Debug)]
pub(in crate::engine::compiler) struct ParentCaptureSummary {
    pub(in crate::engine::compiler) first_local: u32,
    pub(in crate::engine::compiler) window_locals: u32,
}

impl ParentCaptureSummary {
    pub(in crate::engine::compiler) const SPILLED: u32 = 1 << 20;

    #[inline]
    pub(in crate::engine::compiler) fn local_location(&self, local: u16) -> u32 {
        let local = u32::from(local);
        if local < self.window_locals {
            self.first_local + local
        } else {
            Self::SPILLED + (local - self.window_locals)
        }
    }
}

/// One function in Register HIR form.
#[derive(Debug)]
pub(in crate::engine::compiler) struct HirFunction {
    pub(in crate::engine::compiler) body_parsed: bool,
    pub(in crate::engine::compiler) parent: Option<ParentLink>,
    pub(in crate::engine::compiler) kind: FunctionKind,
    pub(in crate::engine::compiler) execution_kind: ExecutionKind,
    pub(in crate::engine::compiler) class_constructor: bool,
    pub(in crate::engine::compiler) derived_class_constructor: bool,
    pub(in crate::engine::compiler) class_initializer_kind: Option<ClassInitializerKind>,
    pub(in crate::engine::compiler) class_private_brand: bool,
    pub(in crate::engine::compiler) super_call_allowed: bool,
    pub(in crate::engine::compiler) super_allowed: bool,
    pub(in crate::engine::compiler) arguments_forbidden: bool,
    pub(in crate::engine::compiler) source: FunctionSourceInfo,
    pub(in crate::engine::compiler) function_name: Option<NameId>,
    pub(in crate::engine::compiler) private_name_binding: bool,
    pub(in crate::engine::compiler) function_name_local: Option<u16>,
    pub(in crate::engine::compiler) arguments_local: Option<u16>,
    pub(in crate::engine::compiler) home_object_local: Option<u16>,
    pub(in crate::engine::compiler) active_function_local: Option<u16>,
    pub(in crate::engine::compiler) this_local: Option<u16>,
    pub(in crate::engine::compiler) new_target_local: Option<u16>,
    pub(in crate::engine::compiler) needs_home_object: bool,
    pub(in crate::engine::compiler) has_direct_eval: bool,
    pub(in crate::engine::compiler) has_with_statement: bool,

    pub(in crate::engine::compiler) parameters: Vec<Option<NameId>>,
    pub(in crate::engine::compiler) parameter_names: Vec<NameId>,
    pub(in crate::engine::compiler) defined_argument_count: usize,
    pub(in crate::engine::compiler) has_simple_parameter_list: bool,
    pub(in crate::engine::compiler) rest_parameter: Option<u16>,
    pub(in crate::engine::compiler) rest_pattern_start: Option<u16>,
    pub(in crate::engine::compiler) parameter_scope: Option<ScopeId>,
    pub(in crate::engine::compiler) parameter_locals: Vec<u16>,
    pub(in crate::engine::compiler) parameter_local_reservation_count: Option<usize>,
    pub(in crate::engine::compiler) parameter_argument_locals: Vec<Option<u16>>,
    pub(in crate::engine::compiler) parameter_pattern_bindings: Vec<HirParameterPatternBinding>,
    pub(in crate::engine::compiler) pattern_parameter_initialization: bool,

    pub(in crate::engine::compiler) locals: Vec<NameId>,
    pub(in crate::engine::compiler) scopes: Vec<IrScope>,
    pub(in crate::engine::compiler) bindings: Vec<IrBinding>,
    pub(in crate::engine::compiler) global_declarations: Vec<IrGlobalDeclaration>,
    global_declaration_index: Option<Box<FxHashMap<NameId, FirstGlobalDeclarations>>>,
    pub(in crate::engine::compiler) hoisted_functions: Vec<IrHoistedFunction>,
    pub(in crate::engine::compiler) function_hoists_installed: bool,
    pub(in crate::engine::compiler) pseudo_binding_prologues_installed: bool,
    pub(in crate::engine::compiler) scoped_functions: Vec<IrScopedFunction>,
    pub(in crate::engine::compiler) var_scope: ScopeId,
    pub(in crate::engine::compiler) body_scope: ScopeId,
    pub(in crate::engine::compiler) eval_ret_local: Option<u16>,
    pub(in crate::engine::compiler) synthetic_locals: Vec<SyntheticLocal>,

    // ---- Register HIR CFG & value pools ----
    pub(in crate::engine::compiler) blocks: Vec<HirBlock>,
    pub(in crate::engine::compiler) regions: Vec<HirRegion>,
    pub(in crate::engine::compiler) arg_pool: Vec<VReg>,
    pub(in crate::engine::compiler) next_vreg: u32,
    /// Number of 3-slot iterator records allocated inside this function.
    pub(in crate::engine::compiler) iter_vars: u16,
    /// Number of 1-slot `finally` return-PC locals allocated inside this function.
    pub(in crate::engine::compiler) ret_vars: u16,
    /// QuickJS-compatible maximum reachable logical stack depth (populated after resolution).
    pub(in crate::engine::compiler) max_compat_stack: u16,
    /// Cold side tables for spans, method/class/super payloads, and unresolved refs.
    pub(in crate::engine::compiler) cold: HirColdOps,

    pub(in crate::engine::compiler) constants: Vec<HirConstant>,
    pub(in crate::engine::compiler) string_constants: Option<Box<FxHashMap<JsString, u32>>>,
    pub(in crate::engine::compiler) closure_variables: Vec<ClosureVariable>,
    pub(in crate::engine::compiler) closure_index: Option<Box<FxHashMap<ClosureKey, u16>>>,
    pub(in crate::engine::compiler) strict: bool,
    /// Computed per-local metadata populated after resolution.
    pub(in crate::engine::compiler) local_info: Vec<LocalInfo>,
    /// Compact streaming outline retained between Pass 1 summary parse and
    /// Pass 2 per-function HIR materialization (`None` in full eager parse).
    pub(in crate::engine::compiler) outline: Option<Box<FunctionOutline>>,
    /// Compact Pass-1 name-resolution cache carried on the skeleton to Pass 2
    /// (`resolve_single_function_hir`) and immediately released on consumption
    /// or error.
    pub(in crate::engine::compiler) resolved_refs:
        crate::engine::compiler::resolution::ResolvedRefCache,
    #[cfg(test)]
    hir_live_tracked: bool,
    #[cfg(test)]
    hir_tracked_blocks: usize,
    #[cfg(test)]
    hir_tracked_insns: usize,
}

impl HirFunction {
    pub(in crate::engine::compiler) fn new(
        parent: Option<ParentLink>,
        kind: FunctionKind,
        source: FunctionSourceInfo,
        options: FunctionHirOptions,
        names: &mut NameTable,
    ) -> Result<Self, Error> {
        Self::new_inner(parent, kind, source, options, names, None)
    }

    pub(in crate::engine::compiler) fn new_summary(
        parent: Option<ParentLink>,
        kind: FunctionKind,
        source: FunctionSourceInfo,
        options: FunctionHirOptions,
        names: &mut NameTable,
        body_kind: FunctionBodyKind,
    ) -> Result<Self, Error> {
        Self::new_inner(
            parent,
            kind,
            source,
            options,
            names,
            Some(Box::new(FunctionOutline::new(body_kind))),
        )
    }

    fn new_inner(
        parent: Option<ParentLink>,
        kind: FunctionKind,
        source: FunctionSourceInfo,
        options: FunctionHirOptions,
        names: &mut NameTable,
        outline: Option<Box<FunctionOutline>>,
    ) -> Result<Self, Error> {
        let super_capabilities = options.super_capabilities.validated()?;
        if options.derived_class_constructor
            && (!options.class_constructor
                || kind != FunctionKind::Method
                || super_capabilities != SuperCapabilities::CALL_AND_PROPERTY)
        {
            return Err(Error::internal("derived constructor metadata is malformed"));
        }
        let parameter_count = options.parameters.len();
        if options.defined_argument_count > options.parameters.len()
            || (options.has_simple_parameter_list
                && (options.defined_argument_count != options.parameters.len()
                    || options.rest_parameter.is_some()
                    || options.parameters.iter().any(Option::is_none)))
            || options.rest_parameter.is_some_and(|rest| {
                usize::from(rest) + 1 != options.parameters.len()
                    || options.defined_argument_count != usize::from(rest)
                    || options.has_simple_parameter_list
                    || options.parameters[usize::from(rest)].is_none()
            })
        {
            return Err(Error::internal("formal parameter metadata is malformed"));
        }
        let (locals, eval_ret_local, synthetic_locals) =
            if matches!(kind, FunctionKind::Script | FunctionKind::Eval(_)) {
                (
                    vec![names.intern(EVAL_RET_LOCAL_NAME)],
                    Some(0),
                    vec![SyntheticLocal {
                        index: 0,
                        kind: SyntheticLocalKind::EvalCompletion,
                    }],
                )
            } else {
                (Vec::new(), None, Vec::new())
            };
        let function_root = ScopeId(0);
        let body = ScopeId(1);
        let scopes = vec![
            IrScope {
                parent: None,
                kind: ScopeKind::FunctionRoot,
                is_parameter_initializer: false,
                bindings: Vec::new(),
                bindings_by_name: Default::default(),
            },
            IrScope {
                parent: Some(function_root),
                kind: if matches!(
                    kind,
                    FunctionKind::Script | FunctionKind::Module | FunctionKind::Eval(_)
                ) {
                    ScopeKind::ProgramBody
                } else {
                    ScopeKind::FunctionBody
                },
                is_parameter_initializer: false,
                bindings: Vec::new(),
                bindings_by_name: Default::default(),
            },
        ];
        let is_summary = outline.is_some();
        let blocks = if is_summary {
            Vec::new()
        } else {
            let mut entry = HirBlock::new(RegionId::NONE);
            if matches!(
                kind,
                FunctionKind::Ordinary
                    | FunctionKind::Method
                    | FunctionKind::Arrow
                    | FunctionKind::Eval(_)
            ) {
                entry
                    .ops
                    .push(HirInsn::new(VReg::NONE, None, HirOp::EnterScope(body)));
            }
            vec![entry]
        };
        #[cfg(test)]
        let (hir_live_tracked, hir_tracked_blocks, hir_tracked_insns) = if is_summary {
            (false, 0, 0)
        } else {
            let b = blocks.len();
            let i = blocks.iter().map(|blk| blk.ops.len()).sum();
            (outline::lifecycle::on_function_create(b, i), b, i)
        };
        let mut function = Self {
            body_parsed: false,
            parent,
            kind,
            execution_kind: ExecutionKind::Normal,
            class_constructor: options.class_constructor,
            derived_class_constructor: options.derived_class_constructor,
            class_initializer_kind: None,
            class_private_brand: false,
            super_call_allowed: super_capabilities.super_call_allowed,
            super_allowed: super_capabilities.super_allowed,
            arguments_forbidden: false,
            source,
            function_name: options.function_name,
            private_name_binding: options.private_name_binding,
            function_name_local: None,
            arguments_local: None,
            home_object_local: None,
            active_function_local: None,
            this_local: None,
            new_target_local: None,
            needs_home_object: false,
            parameters: options.parameters,
            parameter_names: Vec::new(),
            defined_argument_count: options.defined_argument_count,
            has_simple_parameter_list: options.has_simple_parameter_list,
            rest_parameter: options.rest_parameter,
            rest_pattern_start: None,
            parameter_scope: None,
            parameter_locals: Vec::new(),
            parameter_local_reservation_count: None,
            parameter_argument_locals: vec![None; parameter_count],
            parameter_pattern_bindings: Vec::new(),
            pattern_parameter_initialization: false,
            locals,
            scopes,
            bindings: Vec::new(),
            global_declarations: Vec::new(),
            global_declaration_index: None,
            hoisted_functions: Vec::new(),
            function_hoists_installed: false,
            pseudo_binding_prologues_installed: false,
            scoped_functions: Vec::new(),
            var_scope: function_root,
            body_scope: body,
            eval_ret_local,
            synthetic_locals,
            blocks,
            regions: Vec::new(),
            arg_pool: Vec::new(),
            next_vreg: 0,
            iter_vars: 0,
            ret_vars: 0,
            max_compat_stack: 0,
            cold: HirColdOps::default(),
            constants: Vec::new(),
            string_constants: None,
            closure_variables: Vec::new(),
            closure_index: None,
            strict: options.strict,
            has_direct_eval: false,
            has_with_statement: false,
            local_info: Vec::new(),
            outline,
            resolved_refs: crate::engine::compiler::resolution::ResolvedRefCache::default(),
            #[cfg(test)]
            hir_live_tracked,
            #[cfg(test)]
            hir_tracked_blocks,
            #[cfg(test)]
            hir_tracked_insns,
        };
        for (index, name) in function.parameters.clone().into_iter().enumerate() {
            let Some(name) = name else {
                continue;
            };
            let index = u16::try_from(index)
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
            function.parameter_names.push(name);
            function.add_binding(
                function.var_scope,
                function.var_scope,
                name,
                BindingStorage::Argument(index),
                BindingKind::Normal,
                None,
            );
        }
        Ok(function)
    }

    // ---- Register HIR construction helpers ----

    #[inline]
    pub(in crate::engine::compiler) fn is_summary(&self) -> bool {
        self.outline.is_some()
    }

    #[inline]
    pub(in crate::engine::compiler) fn sync_live_counts(&mut self) {
        #[cfg(test)]
        if self.hir_live_tracked {
            let new_blocks = self.blocks.len();
            let new_insns = self.blocks.iter().map(|b| b.ops.len()).sum();
            if new_blocks != self.hir_tracked_blocks || new_insns != self.hir_tracked_insns {
                outline::lifecycle::on_function_sync(
                    self.hir_tracked_blocks,
                    self.hir_tracked_insns,
                    new_blocks,
                    new_insns,
                );
                self.hir_tracked_blocks = new_blocks;
                self.hir_tracked_insns = new_insns;
            }
        }
    }

    #[inline]
    pub(in crate::engine::compiler) fn fresh_vreg(&mut self) -> VReg {
        let v = VReg(self.next_vreg);
        self.next_vreg += 1;
        v
    }

    #[inline]
    pub(in crate::engine::compiler) fn alloc_block(&mut self, region: RegionId) -> BlockId {
        let id = BlockId(self.blocks.len() as u32);
        self.blocks.push(HirBlock::new(region));
        id
    }

    #[inline]
    pub(in crate::engine::compiler) fn add_block_param(&mut self, block: BlockId) -> VReg {
        let v = self.fresh_vreg();
        if !self.is_summary() {
            self.blocks[block.index()].params.push(v);
        }
        v
    }

    #[inline]
    pub(in crate::engine::compiler) fn push_args(&mut self, args: &[VReg]) -> VRegRange {
        if args.is_empty() || self.is_summary() {
            return VRegRange::EMPTY;
        }
        let start = self.arg_pool.len() as u32;
        self.arg_pool.extend_from_slice(args);
        VRegRange {
            start,
            len: args.len() as u32,
        }
    }

    #[inline]
    pub(in crate::engine::compiler) fn args_slice(&self, range: VRegRange) -> &[VReg] {
        let start = range.start as usize;
        &self.arg_pool[start..start + range.len as usize]
    }

    #[inline]
    pub(in crate::engine::compiler) fn push_region(
        &mut self,
        parent: RegionId,
        kind: HirRegionKind,
        opened_site: Option<SourceOffset>,
    ) -> RegionId {
        if self.is_summary() {
            return RegionId::NONE;
        }
        let id = RegionId(self.regions.len() as u32);
        self.regions.push(HirRegion {
            parent,
            kind,
            opened_site: opened_site.map_or(HirInsn::NO_SITE, SourceOffset::get),
        });
        id
    }

    #[inline]
    pub(in crate::engine::compiler) fn alloc_iter_var(&mut self) -> Result<IterVar, Error> {
        let id = self.iter_vars;
        self.iter_vars = self
            .iter_vars
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::JsInternal, "too many iterator variables"))?;
        Ok(IterVar(id))
    }

    #[inline]
    pub(in crate::engine::compiler) fn alloc_ret_var(&mut self) -> Result<RetVar, Error> {
        let id = self.ret_vars;
        self.ret_vars = self
            .ret_vars
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::JsInternal, "too many finally clauses"))?;
        Ok(RetVar(id))
    }

    #[inline]
    pub(in crate::engine::compiler) fn record_compat_peak(&mut self, block: BlockId, peak: usize) {
        if self.is_summary() {
            return;
        }
        let b = &mut self.blocks[block.index()];
        let peak = u32::try_from(peak).unwrap_or(u32::MAX);
        if peak > b.compat_stack_peak {
            b.compat_stack_peak = peak;
        }
    }

    pub(in crate::engine::compiler) fn allocate_derived_constructor_pseudo_bindings(
        &mut self,
        names: &mut NameTable,
    ) -> Result<(), Error> {
        if !self.derived_class_constructor
            || !self.class_constructor
            || self.kind != FunctionKind::Method
            || self.active_function_local.is_some()
            || self.this_local.is_some()
        {
            return Err(Error::internal(
                "derived constructor pseudo bindings were allocated in an invalid phase",
            ));
        }
        if self.locals.len().saturating_add(2) > MAX_LOCAL_VARIABLES {
            return Err(Error::new(
                ErrorKind::JsInternal,
                "too many local variables",
            ));
        }
        let active_function = u16::try_from(self.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        let active_function_name = names.intern(ACTIVE_FUNCTION_LOCAL_NAME);
        self.locals.push(active_function_name);
        self.active_function_local = Some(active_function);
        self.add_binding(
            self.var_scope,
            self.var_scope,
            active_function_name,
            BindingStorage::Local(active_function),
            BindingKind::Normal,
            None,
        );

        let this = u16::try_from(self.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        let this_name = names.intern(THIS_LOCAL_NAME);
        self.locals.push(this_name);
        self.this_local = Some(this);
        self.add_binding(
            self.var_scope,
            self.var_scope,
            this_name,
            BindingStorage::Local(this),
            BindingKind::Lexical { is_const: false },
            None,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn append_constant(
        &mut self,
        constant: HirConstant,
    ) -> Result<u32, Error> {
        let index = u32::try_from(self.constants.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "out of memory"))?;
        if let HirConstant::Primitive(Value::String(value)) = &constant {
            self.string_constants
                .get_or_insert_with(|| Box::new(FxHashMap::default()))
                .entry(value.clone())
                .or_insert(index);
        }
        self.constants.push(constant);
        Ok(index)
    }

    pub(in crate::engine::compiler) fn add_binding(
        &mut self,
        storage_scope: ScopeId,
        declaration_scope: ScopeId,
        name: NameId,
        storage: BindingStorage,
        kind: BindingKind,
        declaration_span: Option<Span>,
    ) -> BindingId {
        let binding = BindingId(self.bindings.len());
        self.bindings.push(IrBinding {
            name,
            storage_scope,
            declaration_scope,
            storage,
            kind,
            is_scoped_function: false,
            is_scoped_generator: false,
            is_catch_parameter: false,
            declaration_span,
        });
        self.scopes[storage_scope.index()].bindings.push(binding);
        self.scopes[storage_scope.index()].index_binding(name, binding, &self.bindings);
        binding
    }

    pub(in crate::engine::compiler) fn add_synthetic_local(
        &mut self,
        kind: SyntheticLocalKind,
        names: &mut NameTable,
    ) -> Result<u16, Error> {
        if self.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(
                ErrorKind::JsInternal,
                "too many local variables",
            ));
        }
        let index = u16::try_from(self.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        self.locals.push(names.intern(kind.name()));
        self.synthetic_locals.push(SyntheticLocal { index, kind });
        Ok(index)
    }

    pub(in crate::engine::compiler) fn binding_in_scope(
        &self,
        scope: ScopeId,
        name: NameId,
    ) -> Option<&IrBinding> {
        self.binding_id_in_scope(scope, name)
            .map(|binding| &self.bindings[binding.0])
    }

    pub(in crate::engine::compiler) fn binding_id_in_scope(
        &self,
        scope: ScopeId,
        name: NameId,
    ) -> Option<BindingId> {
        self.scopes[scope.index()].binding_named(name, &self.bindings)
    }

    pub(in crate::engine::compiler) fn rebuild_scope_name_index(&mut self, scope: ScopeId) {
        self.scopes[scope.index()].rebuild_name_index(&self.bindings);
    }

    pub(in crate::engine::compiler) fn binding_id_from_scope(
        &self,
        mut scope: ScopeId,
        name: NameId,
    ) -> Option<(ScopeId, BindingId)> {
        loop {
            if let Some(binding) = self.binding_id_in_scope(scope, name) {
                return Some((scope, binding));
            }
            scope = self.scopes[scope.index()].parent?;
        }
    }

    pub(in crate::engine::compiler) fn first_global_declaration_is_normal(
        &self,
        name: NameId,
    ) -> bool {
        self.first_global_declaration(name)
            .is_some_and(|declaration| !declaration.is_lexical)
    }

    pub(in crate::engine::compiler) fn push_global_declaration(
        &mut self,
        declaration: IrGlobalDeclaration,
    ) {
        let index = self.global_declarations.len() as u32;
        let first = self
            .global_declaration_index
            .get_or_insert_with(|| Box::new(FxHashMap::default()))
            .entry(declaration.name)
            .or_insert(FirstGlobalDeclarations {
                any: index,
                normal: FirstGlobalDeclarations::NONE,
                lexical: FirstGlobalDeclarations::NONE,
            });
        let kind = if declaration.is_lexical {
            &mut first.lexical
        } else {
            &mut first.normal
        };
        if *kind == FirstGlobalDeclarations::NONE {
            *kind = index;
        }
        self.global_declarations.push(declaration);
    }

    pub(in crate::engine::compiler) fn first_global_declaration(
        &self,
        name: NameId,
    ) -> Option<&IrGlobalDeclaration> {
        let first = self.global_declaration_index.as_deref()?.get(&name)?;
        self.global_declarations.get(first.any as usize)
    }

    pub(in crate::engine::compiler) fn first_global_declaration_of(
        &self,
        name: NameId,
        is_lexical: bool,
    ) -> Option<&IrGlobalDeclaration> {
        let first = self.global_declaration_index.as_deref()?.get(&name)?;
        let index = if is_lexical {
            first.lexical
        } else {
            first.normal
        };
        self.global_declarations.get(index as usize)
    }

    pub(in crate::engine::compiler) fn binding_from_scope(
        &self,
        mut scope: ScopeId,
        name: NameId,
    ) -> Option<ResolvedBinding> {
        loop {
            if let Some(binding) = self.binding_in_scope(scope, name) {
                return Some(ResolvedBinding {
                    storage: binding.storage,
                    kind: binding.kind,
                });
            }
            scope = self.scopes[scope.index()].parent?;
        }
    }

    pub(in crate::engine::compiler) fn scope_is_within(
        &self,
        mut scope: ScopeId,
        ancestor: ScopeId,
    ) -> bool {
        loop {
            if scope == ancestor {
                return true;
            }
            let Some(parent) = self.scopes[scope.index()].parent else {
                return false;
            };
            scope = parent;
        }
    }

    /// Release spare growth capacity once parsing completes (only when waste is significant).
    pub(in crate::engine::compiler) fn release_growth(&mut self) {
        let trim_ops = |len: usize, cap: usize| cap > len + 4 && cap > len.saturating_mul(3) / 2;
        for block in &mut self.blocks {
            if block.params.capacity() > block.params.len() {
                block.params.shrink_to_fit();
            }
            if trim_ops(block.ops.len(), block.ops.capacity()) {
                block.ops.shrink_to_fit();
            }
        }
        if trim_ops(self.blocks.len(), self.blocks.capacity()) {
            self.blocks.shrink_to_fit();
        }
        if trim_ops(self.arg_pool.len(), self.arg_pool.capacity()) {
            self.arg_pool.shrink_to_fit();
        }
        if trim_ops(self.constants.len(), self.constants.capacity()) {
            self.constants.shrink_to_fit();
        }
    }

    /// Release all parse/resolution-only tables once identifier resolution and
    /// scope expansion have finished, minimizing peak RSS during backend lowering.
    pub(in crate::engine::compiler) fn release_post_resolution_tables(&mut self) {
        self.cold.release_resolution_tables();
        self.string_constants = None;
        self.global_declaration_index = None;
        self.scopes = Vec::new();
        self.bindings = Vec::new();
        self.global_declarations = Vec::new();
        self.hoisted_functions = Vec::new();
        self.scoped_functions = Vec::new();
        self.closure_index = None;
        self.parameter_pattern_bindings = Vec::new();
        self.synthetic_locals = Vec::new();
        self.resolved_refs.clear();
    }

    /// Compute reverse-postorder of blocks reachable from `BlockId::ENTRY`,
    /// following normal edges and active exception-handler edges.
    pub(in crate::engine::compiler) fn reachable_rpo(&self) -> Vec<BlockId> {
        let n = self.blocks.len();
        if n == 0 {
            return Vec::new();
        }
        if n == 1 {
            return vec![BlockId::ENTRY];
        }
        let mut seen = vec![false; n];
        let mut order = Vec::with_capacity(n);
        // Iterative DFS using a single flat successor buffer (zero per-block Vecs).
        let mut succ_buf: Vec<BlockId> = Vec::with_capacity(n * 2);
        let mut stack: Vec<(BlockId, usize, usize)> = Vec::with_capacity(16);
        let push_succs = |bb: BlockId, succ_buf: &mut Vec<BlockId>| -> (usize, usize) {
            let start = succ_buf.len();
            let block = &self.blocks[bb.index()];
            block.term.for_each_succ(|s| succ_buf.push(s));
            let mut r = block.region;
            while !r.is_none() {
                let reg = self.regions[r.index()];
                if let HirRegionKind::Catch { handler } = reg.kind {
                    succ_buf.push(handler);
                }
                r = reg.parent;
            }
            let end = succ_buf.len();
            // Visit higher BlockIds first in postorder DFS so that after
            // `order.reverse()` lower BlockIds (loop bodies, earlier arms,
            // local catch handlers) stay adjacent to their header instead of
            // being pushed past the rest of the function.
            let slice = &mut succ_buf[start..end];
            if slice.len() == 2 {
                if slice[0].0 < slice[1].0 {
                    slice.swap(0, 1);
                }
            } else if slice.len() > 2 {
                slice.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
            }
            (start, end)
        };
        seen[BlockId::ENTRY.index()] = true;
        let (s, e) = push_succs(BlockId::ENTRY, &mut succ_buf);
        stack.push((BlockId::ENTRY, s, e));
        while let Some((bb, idx, end)) = stack.last_mut() {
            if *idx < *end {
                let next = succ_buf[*idx];
                *idx += 1;
                if !seen[next.index()] {
                    seen[next.index()] = true;
                    let (ns, ne) = push_succs(next, &mut succ_buf);
                    stack.push((next, ns, ne));
                }
            } else {
                let bb = *bb;
                stack.pop();
                order.push(bb);
            }
        }
        order.reverse();
        order
    }
}

#[cfg(test)]
impl Drop for HirFunction {
    fn drop(&mut self) {
        if self.hir_live_tracked {
            outline::lifecycle::on_function_drop(self.hir_tracked_blocks, self.hir_tracked_insns);
            self.hir_live_tracked = false;
            self.hir_tracked_blocks = 0;
            self.hir_tracked_insns = 0;
        }
    }
}

/// Complete compilation unit of functions produced by parsing.
///
/// Each slot holds `Option<Box<HirFunction>>` so the backend can take
/// ownership and drop every function immediately after publishing its
/// `oxide_core::CodeUnit`.
#[derive(Debug)]
pub(crate) struct HirTree<'source> {
    pub(in crate::engine::compiler) functions: Vec<Option<Box<HirFunction>>>,
    pub(in crate::engine::compiler) names: NameTable,
    pub(in crate::engine::compiler) source: std::borrow::Cow<'source, SourceText>,
    pub(in crate::engine::compiler) filename: JsString,
    pub(in crate::engine::compiler) module: Option<module::IrModule>,
    pub(in crate::engine::compiler) pending_unsupported: Option<Error>,
    pub(in crate::engine::compiler) path_scratch: Vec<FunctionId>,
}

impl<'source> HirTree<'source> {
    #[inline]
    pub(in crate::engine::compiler) fn func(&self, id: FunctionId) -> &HirFunction {
        self.functions[id]
            .as_deref()
            .expect("HIR function already consumed")
    }

    #[inline]
    pub(in crate::engine::compiler) fn func_mut(&mut self, id: FunctionId) -> &mut HirFunction {
        self.functions[id]
            .as_deref_mut()
            .expect("HIR function already consumed")
    }

    #[inline]
    pub(in crate::engine::compiler) fn take_func(&mut self, id: FunctionId) -> Box<HirFunction> {
        self.functions[id]
            .take()
            .expect("HIR function already consumed")
    }
}

#[cfg(test)]
mod tests {
    use super::HirConstant;

    #[test]
    fn rare_constants_do_not_widen_constant_table() {
        assert!(
            size_of::<HirConstant>() <= 24,
            "HirConstant size was {}",
            size_of::<HirConstant>()
        );
    }
}
