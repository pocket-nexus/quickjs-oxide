//! Root compilation entry points: Script, Module, and Indirect Eval,
//! plus single-function HIR materialization from Pass-1 outlines.

use crate::engine::api::error::Error;
use crate::engine::compiler::EvalCompileContext;
use crate::engine::compiler::arrow::ArrowHead;
use crate::engine::compiler::destructuring::ParenthesizedParameterScan;
use crate::engine::compiler::hir::{
    ClassInitItem, ClassInitializerKind, EvalKind, ExecutionKind, FunctionBodyKind,
    FunctionHirOptions, FunctionId, FunctionKind, FunctionSourceInfo, HirConstant, HirFunction,
    HirOp, HirTerminator, HirTree, IdentAccess, LexerCheckpoint, PrivateAccess, SuperCapabilities,
    VReg,
};
use crate::engine::compiler::lexer::{
    LexContext, Lexer, LexerOptions, LexicalGoal, Position, Punctuator, Span, Token, TokenKind,
};
use crate::engine::compiler::model::bindings::BindingKind;
use crate::engine::compiler::module;
use crate::engine::compiler::names::NameTable;
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::{
    InMode, ModuleDeclarationExport, ParseMode, Parser, RootCompileContext, SingleFunctionSkipState,
};
use crate::engine::compiler::parser::diagnostics::{lex_error, source_offset};
use crate::engine::compiler::validate_source_length;
use crate::engine::value::{JsString, PrimitiveValue as Value};
use crate::source::SourceOffset;
use crate::source::text::SourceText;

impl<'source> Parser<'source> {
    #[cfg(test)]
    pub(in crate::engine::compiler) fn parse(
        source: &'source str,
        filename: JsString,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root(source, None, filename, RootCompileContext::Script)
    }

    #[cfg(test)]
    pub(in crate::engine::compiler) fn parse_module_source(
        source: &'source SourceText,
        filename: JsString,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Module,
        )
    }

    pub(in crate::engine::compiler) fn parse_script_source(
        source: &'source SourceText,
        filename: JsString,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root_with_mode(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Script,
            ParseMode::Full,
        )
    }

    #[cfg(test)]
    pub(in crate::engine::compiler) fn parse_eval_source(
        source: &'source SourceText,
        filename: JsString,
        context: EvalCompileContext,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Eval(context),
        )
    }

    pub(in crate::engine::compiler) fn parse_script_outline(
        source: &'source SourceText,
        filename: JsString,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root_with_mode(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Script,
            ParseMode::Summary,
        )
    }

    pub(in crate::engine::compiler) fn parse_eval_outline(
        source: &'source SourceText,
        filename: JsString,
        context: EvalCompileContext,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root_with_mode(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Eval(context),
            ParseMode::Summary,
        )
    }

    pub(in crate::engine::compiler) fn parse_module_outline(
        source: &'source SourceText,
        filename: JsString,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root_with_mode(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Module,
            ParseMode::Summary,
        )
    }

    #[cfg(test)]
    pub(in crate::engine::compiler) fn parse_root(
        source: &'source str,
        source_text: Option<&'source SourceText>,
        filename: JsString,
        context: RootCompileContext,
    ) -> Result<HirTree<'source>, Error> {
        Self::parse_root_with_mode(source, source_text, filename, context, ParseMode::Full)
    }

    fn parse_root_with_mode(
        source: &'source str,
        source_text: Option<&'source SourceText>,
        filename: JsString,
        context: RootCompileContext,
        parse_mode: ParseMode,
    ) -> Result<HirTree<'source>, Error> {
        #[cfg(test)]
        crate::engine::compiler::budget::path_probe::record_root_parse(
            parse_mode == ParseMode::Summary,
        );
        validate_source_length(source.len())?;
        let is_module = matches!(&context, RootCompileContext::Module);
        let (root_kind, inherited_strict) = match context {
            RootCompileContext::Script => (FunctionKind::Script, false),
            RootCompileContext::Module => (FunctionKind::Module, true),
            RootCompileContext::Eval(ctx) => {
                if ctx.kind != EvalKind::Indirect {
                    return Err(Error::internal(
                        "eval compiler only compiles indirect eval roots",
                    ));
                }
                (FunctionKind::Eval(EvalKind::Indirect), false)
            }
        };
        let lexer_options = LexerOptions {
            context: LexContext {
                strict: inherited_strict,
                module: is_module,
                ..LexContext::default()
            },
            allow_html_comments: !is_module,
        };
        let mut lexer = match source_text {
            Some(source) => Lexer::with_source_text(source, lexer_options),
            None => Lexer::with_options(source, lexer_options),
        };
        let first_token = lexer.next_token().map_err(lex_error)?;
        let source_span = first_token.span;
        let mut names = NameTable::new();
        for synthetic in [
            crate::engine::compiler::EVAL_RET_LOCAL_NAME,
            crate::engine::compiler::FINALLY_EVAL_RET_LOCAL_NAME,
            "arguments",
            crate::engine::compiler::pseudo_binding::THIS_LOCAL_NAME,
            crate::engine::compiler::pseudo_binding::NEW_TARGET_LOCAL_NAME,
            crate::engine::compiler::pseudo_binding::HOME_OBJECT_LOCAL_NAME,
            crate::engine::compiler::pseudo_binding::ACTIVE_FUNCTION_LOCAL_NAME,
        ] {
            names.intern(synthetic);
        }
        if is_module {
            names.intern(module::MODULE_IMPORT_META_BINDING_NAME);
            names.intern(module::MODULE_DEFAULT_BINDING_NAME);
        }
        let function_name = (!is_module).then(|| names.intern("<eval>"));
        let root_source_info = FunctionSourceInfo {
            span: source_span,
            definition: SourceOffset::try_from_usize(0)
                .map_err(|error| Error::internal(error.to_string()))?,
            range: None,
        };
        let root_options = FunctionHirOptions {
            function_name,
            private_name_binding: false,
            class_constructor: false,
            derived_class_constructor: false,
            parameters: Vec::new(),
            defined_argument_count: 0,
            has_simple_parameter_list: true,
            rest_parameter: None,
            strict: inherited_strict,
            super_capabilities: SuperCapabilities::NONE,
        };
        let placeholder_cp = LexerCheckpoint {
            token_start: first_token.span.start,
            token_lex_context: lexer.context(),
            token_goal: LexicalGoal::Div,
            future_lex_context: lexer.context(),
            line_terminator_before: first_token.line_terminator_before,
            previous_end: None,
        };
        let root_function = if parse_mode == ParseMode::Summary {
            FunctionBuilder::new_summary(
                None,
                root_kind,
                root_source_info,
                root_options,
                &mut names,
                FunctionBodyKind::Root {
                    is_module,
                    strict: inherited_strict,
                    entry: placeholder_cp,
                },
            )?
        } else {
            FunctionBuilder::new(None, root_kind, root_source_info, root_options, &mut names)?
        };
        let mut parser = Self {
            token_context: (lexer.context(), LexicalGoal::Div),
            lexer,
            names,
            token: first_token,
            previous_end: None,
            current_function: 0,
            in_mode: InMode::Allow,
            anonymous_function_definition: None,
            pending_unsupported: None,
            lookahead: Default::default(),
            stack_guard: crate::engine::compiler::stack_guard::ParserStackGuard::new(),
            module: is_module.then(module::IrModule::default),
            in_module: is_module,
            parse_mode,
            single_skip: None,
            module_declaration_export: ModuleDeclarationExport::None,
            module_declaration_export_target: None,
            functions: vec![root_function],
        };
        if is_module {
            parser.functions[0].execution_kind = ExecutionKind::Async;
            parser.functions[0].context.in_function_body = true;
        }
        let strict =
            inherited_strict || parser.directive_prologue_has_use_strict(inherited_strict)?;
        parser.relex_current_with_strict(strict)?;
        parser.functions[0].strict = strict;
        if parse_mode == ParseMode::Summary {
            let entry = parser.checkpoint();
            if let Some(outline) = parser.functions[0].hir.outline.as_deref_mut() {
                outline.body_kind = FunctionBodyKind::Root {
                    is_module,
                    strict,
                    entry,
                };
            }
        }
        if is_module {
            parser.parse_module_body()?;
        } else {
            parser.parse_script_body()?;
        }
        if parse_mode == ParseMode::Summary {
            let lookahead = parser.lookahead.get_mut();
            for (func_id, hint) in lookahead.summary_bool_hints.drain(..) {
                if let Some(outline) = parser
                    .functions
                    .get(func_id)
                    .and_then(|f| f.hir.outline.as_deref())
                {
                    outline.push_lookahead_bool_hint(hint);
                }
            }
            for (func_id, hint) in lookahead.summary_for_head_hints.drain(..) {
                if let Some(outline) = parser
                    .functions
                    .get(func_id)
                    .and_then(|f| f.hir.outline.as_deref())
                {
                    outline.push_for_head_hint(hint);
                }
            }
        }
        let functions = parser
            .functions
            .into_iter()
            .map(|f| f.finish().map(Some))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(HirTree {
            functions,
            names: parser.names,
            source: source_text.map_or_else(
                || std::borrow::Cow::Owned(SourceText::from_utf8(source)),
                std::borrow::Cow::Borrowed,
            ),
            filename,
            module: parser.module,
            pending_unsupported: parser.pending_unsupported,
            path_scratch: Vec::new(),
        })
    }

    /// Pass 2: materialize ONLY `skeleton`'s full `HirFunction` from its
    /// Pass-1 `FunctionOutline`, skipping every direct child function / class
    /// initializer in O(1) via pre-recorded checkpoints.
    pub(in crate::engine::compiler) fn materialize_function_hir(
        source: &'source SourceText,
        names: &mut NameTable,
        in_module: bool,
        module_has_import_meta: bool,
        skeleton: &HirFunction,
        direct_children: Vec<(FunctionId, Option<LexerCheckpoint>)>,
    ) -> Result<(Box<HirFunction>, Option<module::IrModule>), Error> {
        #[cfg(test)]
        crate::engine::compiler::budget::path_probe::record_materialize();
        let outline = skeleton.outline.as_deref().ok_or_else(|| {
            Error::internal("streaming materialize called without FunctionOutline")
        })?;

        let (initial_strict, initial_options, new_target_allowed, initial_in_mode) = match &outline
            .body_kind
        {
            FunctionBodyKind::Root { strict, .. } => (
                *strict,
                FunctionHirOptions {
                    function_name: skeleton.function_name,
                    private_name_binding: false,
                    class_constructor: false,
                    derived_class_constructor: false,
                    parameters: Vec::new(),
                    defined_argument_count: 0,
                    has_simple_parameter_list: true,
                    rest_parameter: None,
                    strict: *strict,
                    super_capabilities: SuperCapabilities::NONE,
                },
                None,
                InMode::Allow,
            ),
            FunctionBodyKind::Function {
                options,
                parent_strict,
                function_name,
                ..
            } => (
                *parent_strict,
                FunctionHirOptions {
                    function_name: function_name.map(|(n, _)| n),
                    private_name_binding: options.private_name_binding && function_name.is_some(),
                    class_constructor: options.class_constructor,
                    derived_class_constructor: options.derived_class_constructor,
                    defined_argument_count: 0,
                    has_simple_parameter_list: true,
                    rest_parameter: None,
                    parameters: Vec::new(),
                    strict: *parent_strict,
                    super_capabilities: SuperCapabilities {
                        super_call_allowed: skeleton.super_call_allowed,
                        super_allowed: skeleton.super_allowed,
                    },
                },
                None,
                InMode::Allow,
            ),
            FunctionBodyKind::Arrow {
                parent_strict,
                super_capabilities,
                new_target_allowed,
                in_mode,
                ..
            } => (
                *parent_strict,
                FunctionHirOptions {
                    function_name: None,
                    private_name_binding: false,
                    class_constructor: false,
                    derived_class_constructor: false,
                    defined_argument_count: 0,
                    has_simple_parameter_list: true,
                    rest_parameter: None,
                    parameters: Vec::new(),
                    strict: *parent_strict,
                    super_capabilities: *super_capabilities,
                },
                Some(*new_target_allowed),
                *in_mode,
            ),
            FunctionBodyKind::StaticBlock { .. } | FunctionBodyKind::ClassInitializer { .. } => (
                true,
                FunctionHirOptions {
                    function_name: skeleton.function_name,
                    private_name_binding: false,
                    class_constructor: false,
                    derived_class_constructor: false,
                    parameters: Vec::new(),
                    defined_argument_count: 0,
                    has_simple_parameter_list: true,
                    rest_parameter: None,
                    strict: true,
                    super_capabilities: SuperCapabilities::PROPERTY,
                },
                None,
                InMode::Allow,
            ),
            FunctionBodyKind::DefaultClassCtor { derived, .. } => (
                true,
                FunctionHirOptions {
                    function_name: skeleton.function_name,
                    private_name_binding: false,
                    class_constructor: true,
                    derived_class_constructor: *derived,
                    parameters: Vec::new(),
                    defined_argument_count: 0,
                    has_simple_parameter_list: true,
                    rest_parameter: None,
                    strict: true,
                    super_capabilities: if *derived {
                        SuperCapabilities::CALL_AND_PROPERTY
                    } else {
                        SuperCapabilities::PROPERTY
                    },
                },
                None,
                InMode::Allow,
            ),
        };

        let lexer_options = LexerOptions {
            context: LexContext {
                strict: initial_strict,
                module: in_module,
                ..LexContext::default()
            },
            allow_html_comments: !in_module,
        };
        let lexer = Lexer::with_source_text(source, lexer_options);
        let first_token = Token {
            kind: TokenKind::Eof,
            span: Span::new(Position::new(0, 1, 1), Position::new(0, 1, 1)),
            line_terminator_before: false,
        };

        let mut builder = FunctionBuilder::new(
            skeleton.parent,
            skeleton.kind,
            skeleton.source.clone(),
            initial_options,
            names,
        )?;
        // Pre-reserve Pass-2 containers from Pass-1 summary counts to avoid
        // repeated Vec growth reallocations and post-parse shrink_to_fit churn.
        let block_cap = (outline.summary_block_count as usize).max(1);
        if block_cap > builder.hir.blocks.len() {
            builder
                .hir
                .blocks
                .reserve_exact(block_cap - builder.hir.blocks.len());
        }
        let entry_ops_cap = (outline.summary_entry_op_count as usize).saturating_add(1);
        if let Some(entry_block) = builder.hir.blocks.first_mut()
            && entry_ops_cap > entry_block.ops.len()
        {
            entry_block
                .ops
                .reserve_exact(entry_ops_cap - entry_block.ops.len());
        }
        let const_cap = skeleton
            .constants
            .len()
            .saturating_add(outline.summary_const_count as usize);
        if const_cap > builder.hir.constants.len() {
            builder
                .hir
                .constants
                .reserve_exact(const_cap - builder.hir.constants.len());
        }
        if skeleton.scopes.len() > builder.hir.scopes.len() {
            builder
                .hir
                .scopes
                .reserve_exact(skeleton.scopes.len() - builder.hir.scopes.len());
        }
        if skeleton.bindings.len() > builder.hir.bindings.len() {
            builder
                .hir
                .bindings
                .reserve_exact(skeleton.bindings.len() - builder.hir.bindings.len());
        }
        if skeleton.locals.len() > builder.hir.locals.len() {
            builder
                .hir
                .locals
                .reserve_exact(skeleton.locals.len() - builder.hir.locals.len());
        }
        if !skeleton.parameters.is_empty() {
            builder
                .hir
                .parameters
                .reserve_exact(skeleton.parameters.len());
            builder
                .hir
                .parameter_argument_locals
                .reserve_exact(skeleton.parameters.len());
        }
        if !skeleton.parameter_names.is_empty() {
            builder
                .hir
                .parameter_names
                .reserve_exact(skeleton.parameter_names.len());
        }
        if !skeleton.global_declarations.is_empty() {
            builder
                .hir
                .global_declarations
                .reserve_exact(skeleton.global_declarations.len());
        }
        let ident_refs = outline.summary_ident_ref_count as usize;
        if ident_refs > 0 {
            builder.hir.cold.unresolved_idents.reserve_exact(ident_refs);
            builder.hir.cold.spans.reserve_exact(ident_refs);
        }
        // Seed resolution string constants (0..resolution_constant_count) and
        // pre-resolved `closure_variables` BEFORE parsing so every
        // `ClosureVariableName::Constant(idx)` stays valid while literals and
        // `Child(id)` constants append cleanly after them.
        for constant in &skeleton.constants {
            let cloned = match constant {
                HirConstant::Primitive(v) => HirConstant::Primitive(v.clone()),
                HirConstant::AtomString(s) => HirConstant::AtomString(s.clone()),
                _ => {
                    return Err(Error::internal(
                        "unexpected non-string constant on summary skeleton",
                    ));
                }
            };
            builder.hir.append_constant(cloned)?;
        }
        builder.hir.closure_variables = skeleton.closure_variables.clone();
        if builder.hir.closure_variables.len() > 8 {
            let map = builder.hir.closure_index.get_or_insert_with(Box::default);
            for (index, variable) in builder.hir.closure_variables.iter().enumerate() {
                map.entry(crate::engine::compiler::hir::ClosureKey::of(variable))
                    .or_insert(index as u16);
            }
        }

        let (
            mut pass2_cached_regexps,
            mut pass2_bool_hints,
            mut pass2_for_head_hints,
            entry_param_scan,
        ) = match outline.take_pass2_cache() {
            Some(cache) => (
                cache.compiled_regexps,
                cache.lookahead_bool_hints,
                cache.for_head_hints,
                cache.entry_param_scan,
            ),
            None => (Vec::new(), Vec::new(), Vec::new(), None),
        };
        if pass2_cached_regexps.len() > 1
            && !pass2_cached_regexps
                .windows(2)
                .all(|w| w[0].span_start <= w[1].span_start)
        {
            pass2_cached_regexps.sort_by_key(|e| e.span_start);
        }
        pass2_cached_regexps.reverse();
        if pass2_bool_hints.len() > 1 {
            pass2_bool_hints.sort_unstable_by_key(|h| h.start);
        }
        if pass2_for_head_hints.len() > 1 {
            pass2_for_head_hints.sort_unstable_by_key(|h| h.paren_start);
        }
        let preseeded_param_scan = if let Some((start, ctx, scan)) = entry_param_scan {
            Some((start as usize, ctx, scan))
        } else if skeleton.parameter_scope.is_none() {
            match &outline.body_kind {
                FunctionBodyKind::Function {
                    entry,
                    options,
                    parent_context,
                    parent_strict,
                    ..
                } => {
                    let mut param_ctx = *parent_context;
                    param_ctx.strict = *parent_strict;
                    param_ctx.generator = matches!(
                        options.execution_kind,
                        ExecutionKind::Generator | ExecutionKind::AsyncGenerator
                    );
                    param_ctx.async_function = matches!(
                        options.execution_kind,
                        ExecutionKind::Async | ExecutionKind::AsyncGenerator
                    );
                    Some((
                        entry.token_start.byte_offset,
                        param_ctx,
                        Some(ParenthesizedParameterScan {
                            has_assignment: false,
                            bound_name_count: None,
                        }),
                    ))
                }
                FunctionBodyKind::Arrow {
                    entry,
                    head: ArrowHead::Parenthesized,
                    parent_context,
                    parent_strict,
                    parent_execution_kind,
                    parent_is_class_static_block,
                    execution_kind,
                    ..
                } => {
                    let mut param_ctx = *parent_context;
                    param_ctx.strict = *parent_strict;
                    param_ctx.generator = matches!(
                        parent_execution_kind,
                        ExecutionKind::Generator | ExecutionKind::AsyncGenerator
                    );
                    param_ctx.async_function = *execution_kind == ExecutionKind::Async
                        || matches!(
                            parent_execution_kind,
                            ExecutionKind::Async | ExecutionKind::AsyncGenerator
                        )
                        || *parent_is_class_static_block;
                    Some((
                        entry.token_start.byte_offset,
                        param_ctx,
                        Some(ParenthesizedParameterScan {
                            has_assignment: false,
                            bound_name_count: None,
                        }),
                    ))
                }
                _ => None,
            }
        } else {
            None
        };

        let taken_names = std::mem::replace(names, NameTable::new());
        let mut parser = Self {
            token_context: (lexer.context(), LexicalGoal::Div),
            lexer,
            names: taken_names,
            token: first_token,
            previous_end: None,
            current_function: 0,
            in_mode: initial_in_mode,
            anonymous_function_definition: None,
            pending_unsupported: None,
            lookahead: Default::default(),
            stack_guard: crate::engine::compiler::stack_guard::ParserStackGuard::new(),
            module: None,
            in_module,
            parse_mode: ParseMode::SingleFunction,
            single_skip: Some(SingleFunctionSkipState {
                direct_children,
                next_child: 0,
                skipped_class_inits: outline.skipped_class_inits.clone(),
                next_class_init: 0,
                new_target_allowed,
                cached_regexps: pass2_cached_regexps,
            }),
            module_declaration_export: ModuleDeclarationExport::None,
            module_declaration_export_target: None,
            functions: vec![builder],
        };
        {
            let lookahead = parser.lookahead.get_mut();
            lookahead.pass2_bool_hints = pass2_bool_hints;
            lookahead.pass2_for_head_hints = pass2_for_head_hints;
            lookahead.parameter_scan = preseeded_param_scan;
        }

        let parse_res: Result<(), Error> = (|| match &outline.body_kind {
            FunctionBodyKind::Root {
                is_module,
                strict,
                entry,
            } => {
                if *is_module {
                    parser.functions[0].execution_kind = ExecutionKind::Async;
                    parser.functions[0].context.in_function_body = true;
                    parser.module = Some(module::IrModule::default());
                }
                parser.functions[0].strict = *strict;
                parser.restore_checkpoint(*entry)?;
                if *is_module {
                    parser.parse_module_body_with_import_meta(module_has_import_meta)?;
                } else {
                    parser.parse_script_body()?;
                }
                Ok(())
            }
            FunctionBodyKind::Function {
                entry,
                options,
                function_span,
                parent_context,
                parent_strict,
                ..
            } => {
                parser.functions[0].execution_kind = options.execution_kind;
                parser.restore_checkpoint(*entry)?;
                parser.parse_function_body_inner(
                    0,
                    *options,
                    *function_span,
                    None,
                    *parent_context,
                    *parent_strict,
                )?;
                let f = &mut parser.functions[0];
                f.class_constructor = skeleton.class_constructor;
                f.derived_class_constructor = skeleton.derived_class_constructor;
                f.function_name = skeleton.function_name;
                f.source = skeleton.source.clone();
                f.needs_home_object = skeleton.needs_home_object;
                Ok(())
            }
            FunctionBodyKind::Arrow {
                entry,
                head,
                function_span,
                parent_context,
                parent_strict,
                parent_execution_kind,
                parent_is_class_static_block,
                execution_kind,
                arguments_forbidden,
                ..
            } => {
                parser.functions[0].execution_kind = *execution_kind;
                parser.functions[0].arguments_forbidden = *arguments_forbidden;
                parser.restore_checkpoint(*entry)?;
                parser.parse_arrow_body_inner(
                    0,
                    *head,
                    *function_span,
                    *parent_context,
                    *parent_strict,
                    *parent_execution_kind,
                    *parent_is_class_static_block,
                    *execution_kind,
                )?;
                Ok(())
            }
            FunctionBodyKind::StaticBlock {
                entry,
                span,
                parent_context,
            } => {
                parser.functions[0].class_initializer_kind =
                    Some(ClassInitializerKind::StaticBlock);
                parser.functions[0].arguments_forbidden = true;
                parser.functions[0].needs_home_object = true;
                parser.restore_checkpoint(*entry)?;
                let mut block_context = *parent_context;
                block_context.async_function = true;
                parser.set_future_lex_context(block_context);
                parser.expect_punctuator(Punctuator::LeftBrace)?;
                parser.parse_function_body()?;
                let closing = parser.current().span;
                parser.relex_current_with_context(*parent_context)?;
                parser.expect_punctuator(Punctuator::RightBrace)?;
                parser.functions[0].source.range =
                    Some(source_offset(*span)?..source_offset(closing)?);
                Ok(())
            }
            FunctionBodyKind::ClassInitializer {
                is_static, items, ..
            } => {
                parser.functions[0].class_initializer_kind = Some(if *is_static {
                    ClassInitializerKind::StaticElements
                } else {
                    ClassInitializerKind::InstanceFields
                });
                parser.functions[0].arguments_forbidden = true;
                parser.functions[0].needs_home_object = true;
                parser.functions[0].class_private_brand = skeleton.class_private_brand;
                for item in items {
                    match item {
                        ClassInitItem::PublicFixed { value, init, span } => {
                            let (_, this_v) = parser.emit_val_op_at(HirOp::This, None);
                            parser.add_compat_depth(1);
                            let val = if let Some(cp) = init {
                                parser.restore_checkpoint(*cp)?;
                                parser.parse_assignment()?;
                                parser.pop_val()?
                            } else {
                                parser.anonymous_function_definition = None;
                                parser.emit_val_op_at(HirOp::Undefined, None).1
                            };
                            let anonymous = parser.take_anonymous_function_definition();
                            let key_const = parser.add_constant(HirConstant::Primitive(
                                Value::String(value.clone()),
                            ))?;
                            if let Some(definition) = anonymous {
                                parser.emit_anonymous_set_name_fixed(definition, val, key_const)?;
                            }
                            let _ = span;
                            parser.emit_void_at(
                                HirOp::DefineField {
                                    obj: this_v,
                                    name: key_const,
                                    val,
                                },
                                None,
                            );
                            parser.sub_compat_depth(1);
                            parser.anonymous_function_definition = None;
                        }
                        ClassInitItem::PublicComputed {
                            hidden_name,
                            init,
                            span,
                        } => {
                            let (_, this_v) = parser.emit_val_op_at(HirOp::This, None);
                            let scope = parser.current_ir().context.current_scope;
                            let (_, key_v) = parser.emit_unresolved_ident(
                                *hidden_name,
                                *span,
                                scope,
                                IdentAccess::Get,
                                VReg::NONE,
                                VReg::NONE,
                                None,
                            )?;
                            parser.add_compat_depth(2);
                            let val = if let Some(cp) = init {
                                parser.restore_checkpoint(*cp)?;
                                parser.parse_assignment()?;
                                parser.pop_val()?
                            } else {
                                parser.anonymous_function_definition = None;
                                parser.emit_val_op_at(HirOp::Undefined, None).1
                            };
                            if let Some(definition) = parser.take_anonymous_function_definition() {
                                parser.emit_anonymous_set_name_computed(definition, val, key_v)?;
                            }
                            parser.emit_void_at(
                                HirOp::DefineElem {
                                    obj: this_v,
                                    key: key_v,
                                    val,
                                },
                                None,
                            );
                            parser.sub_compat_depth(2);
                            parser.anonymous_function_definition = None;
                        }
                        ClassInitItem::PrivateField { name, init, span } => {
                            let (_, this_v) = parser.emit_val_op_at(HirOp::This, None);
                            parser.add_compat_depth(1);
                            let val = if let Some(cp) = init {
                                parser.restore_checkpoint(*cp)?;
                                parser.parse_assignment()?;
                                parser.pop_val()?
                            } else {
                                parser.anonymous_function_definition = None;
                                parser.emit_val_op_at(HirOp::Undefined, None).1
                            };
                            if let Some(definition) = parser.take_anonymous_function_definition() {
                                let js_name = JsString::try_from_utf8(parser.names.name(*name))?;
                                let name_constant = parser
                                    .add_constant(HirConstant::Primitive(Value::String(js_name)))?;
                                parser.emit_anonymous_set_name_fixed(
                                    definition,
                                    val,
                                    name_constant,
                                )?;
                            }
                            let scope = parser.current_ir().context.current_scope;
                            parser.emit_private_field_operation(
                                *name,
                                *span,
                                scope,
                                PrivateAccess::Define,
                                this_v,
                                val,
                                source_offset(*span)?,
                            )?;
                            parser.sub_compat_depth(1);
                            parser.anonymous_function_definition = None;
                        }
                        ClassInitItem::StaticBlock { child } => {
                            let (skipped_child, _) = parser.next_skipped_child()?;
                            if skipped_child != *child {
                                return Err(Error::internal(
                                    "SingleFunction static block child cursor mismatch",
                                ));
                            }
                            let constant =
                                parser.add_constant(HirConstant::Child(skipped_child))?;
                            let (_, block_closure) =
                                parser.emit_val_op_at(HirOp::MakeClosure(constant), None);
                            parser.emit_void_at(HirOp::CallStaticBlock(block_closure), None);
                        }
                    }
                }
                let (_, undef) = parser.emit_val_op_at(HirOp::Undefined, None);
                parser.terminate(HirTerminator::Return(undef), None);
                Ok(())
            }
            FunctionBodyKind::DefaultClassCtor { derived, .. } => {
                if *derived {
                    parser.functions[0]
                        .allocate_derived_constructor_pseudo_bindings(&mut parser.names)?;
                    parser.emit_derived_class_constructor_body()?;
                } else {
                    parser.emit_base_class_constructor_body();
                }
                let f = &mut parser.functions[0];
                f.function_name = skeleton.function_name;
                f.source = skeleton.source.clone();
                Ok(())
            }
        })();

        // Always restore `names` back into the caller even on error.
        *names = parser.names;
        parse_res?;

        if let Some(skip) = parser.single_skip.as_ref() {
            if skip.next_child != skip.direct_children.len() {
                return Err(Error::internal(
                    "SingleFunction direct child cursor did not consume all children",
                ));
            }
            if skip.next_class_init != skip.skipped_class_inits.len() {
                return Err(Error::internal(
                    "SingleFunction class-init skip cursor did not consume all initializers",
                ));
            }
        }

        let mut hir_fn = parser
            .functions
            .pop()
            .ok_or_else(|| Error::internal("SingleFunction parser lost target function"))?
            .finish()?;

        // Sync any lazily-appended resolution locals/bindings (from descendant
        // captures during Pass-1 summary resolution) onto the materialized HIR.
        if skeleton.locals.len() > outline.parsed_local_count {
            hir_fn
                .locals
                .extend_from_slice(&skeleton.locals[outline.parsed_local_count..]);
        }
        if skeleton.bindings.len() > outline.parsed_binding_count {
            for binding in &skeleton.bindings[outline.parsed_binding_count..] {
                let root = binding.storage_scope;
                let insertion = if matches!(binding.kind, BindingKind::FunctionName { .. }) {
                    hir_fn.scopes[root.index()]
                        .bindings
                        .iter()
                        .position(|b| hir_fn.bindings[b.0].name == binding.name)
                } else {
                    None
                };
                let added = hir_fn.add_binding(
                    binding.storage_scope,
                    binding.declaration_scope,
                    binding.name,
                    binding.storage,
                    binding.kind,
                    binding.declaration_span,
                );
                if let Some(pos) = insertion {
                    hir_fn.scopes[root.index()].bindings.pop();
                    hir_fn.scopes[root.index()].bindings.insert(pos, added);
                    hir_fn.rebuild_scope_name_index(root);
                }
            }
        }
        hir_fn.arguments_local = skeleton.arguments_local;
        hir_fn.function_name_local = skeleton.function_name_local;
        hir_fn.this_local = skeleton.this_local;
        hir_fn.new_target_local = skeleton.new_target_local;
        hir_fn.home_object_local = skeleton.home_object_local;
        hir_fn.active_function_local = skeleton.active_function_local;
        hir_fn.needs_home_object |= skeleton.needs_home_object;
        for (dst, src) in hir_fn
            .global_declarations
            .iter_mut()
            .zip(&skeleton.global_declarations)
        {
            dst.closure_index = src.closure_index;
        }
        hir_fn.sync_live_counts();

        Ok((hir_fn, parser.module))
    }
}
