//! Root compilation and consuming parser completion.

use crate::engine::api::error::Error;
use crate::engine::code::function::metadata::EvalCallerProfile;
use crate::engine::code::function::metadata::EvalCallerVariableTarget;
use crate::engine::code::function::metadata::EvalKind;
use crate::engine::code::function::metadata::EvalRootBinding;
use crate::engine::code::function::metadata::FunctionKind as BytecodeFunctionKind;
use crate::engine::compiler::EvalCompileContext;

use crate::engine::compiler::lexer::LexContext;
use crate::engine::compiler::lexer::Lexer;
use crate::engine::compiler::lexer::LexerOptions;
use crate::engine::compiler::model::ir::function::FunctionIrOptions;
use crate::engine::compiler::model::ir::function::FunctionKind;
use crate::engine::compiler::model::ir::function::FunctionSourceInfo;
use crate::engine::compiler::model::ir::function::FunctionTree;
use crate::engine::compiler::model::ir::function::SuperCapabilities;
use crate::engine::compiler::module;
use crate::engine::compiler::names::NameTable;
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::InMode;
use crate::engine::compiler::parser::context::ModuleDeclarationExport;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::context::RootCompileContext;
use crate::engine::compiler::parser::diagnostics::lex_error;
use crate::engine::compiler::validate_source_length;
use crate::engine::value::JsString;
use crate::source::SourceOffset;
use crate::source::text::SourceText;

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn parse(
        source: &'source str,
        filename: JsString,
    ) -> Result<FunctionTree<'source>, Error> {
        let ts = crate::engine::compiler::is_typescript_filename(&filename.to_utf8_lossy());
        Self::parse_root_with_ts(source, None, filename, RootCompileContext::Script, ts)
    }

    pub(in crate::engine::compiler) fn parse_module(
        source: &'source str,
        filename: JsString,
    ) -> Result<FunctionTree<'source>, Error> {
        let ts = crate::engine::compiler::is_typescript_filename(&filename.to_utf8_lossy());
        Self::parse_root_with_ts(source, None, filename, RootCompileContext::Module, ts)
    }

    pub(in crate::engine::compiler) fn parse_module_source_with_ts(
        source: &'source SourceText,
        filename: JsString,
        typescript: bool,
    ) -> Result<FunctionTree<'source>, Error> {
        Self::parse_root_with_ts(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Module,
            typescript,
        )
    }

    pub(in crate::engine::compiler) fn parse_script_source(
        source: &'source SourceText,
        filename: JsString,
    ) -> Result<FunctionTree<'source>, Error> {
        let ts = crate::engine::compiler::is_typescript_filename(&filename.to_utf8_lossy());
        Self::parse_script_source_with_ts(source, filename, ts)
    }

    pub(in crate::engine::compiler) fn parse_script_source_with_ts(
        source: &'source SourceText,
        filename: JsString,
        typescript: bool,
    ) -> Result<FunctionTree<'source>, Error> {
        Self::parse_root_with_ts(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Script,
            typescript,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::engine::compiler) fn parse_eval(
        source: &'source str,
        filename: JsString,
        context: EvalCompileContext,
    ) -> Result<FunctionTree<'source>, Error> {
        Self::parse_root(source, None, filename, RootCompileContext::Eval(context))
    }

    pub(in crate::engine::compiler) fn parse_eval_source(
        source: &'source SourceText,
        filename: JsString,
        context: EvalCompileContext,
    ) -> Result<FunctionTree<'source>, Error> {
        Self::parse_root(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Eval(context),
        )
    }

    pub(in crate::engine::compiler) fn parse_root(
        source: &'source str,
        source_text: Option<&'source SourceText>,
        filename: JsString,
        context: RootCompileContext,
    ) -> Result<FunctionTree<'source>, Error> {
        Self::parse_root_with_ts(source, source_text, filename, context, false)
    }

    #[cfg(feature = "typescript")]
    pub(in crate::engine::compiler) fn strip_typescript_script(
        source: &'source str,
    ) -> Result<String, Error> {
        let (_, edits) = Self::parse_root_with_ts_inner(
            source,
            None,
            JsString::from_static("<strip.ts>"),
            RootCompileContext::Script,
            true,
            true,
        )?;
        Ok(crate::engine::compiler::typescript::apply_ts_erase_edits(
            source,
            edits.unwrap_or_default(),
        ))
    }

    pub(in crate::engine::compiler) fn parse_root_with_ts(
        source: &'source str,
        source_text: Option<&'source SourceText>,
        filename: JsString,
        context: RootCompileContext,
        typescript: bool,
    ) -> Result<FunctionTree<'source>, Error> {
        let (tree, _) = Self::parse_root_with_ts_inner(
            source,
            source_text,
            filename,
            context,
            typescript,
            false,
        )?;
        Ok(tree)
    }

    #[allow(clippy::type_complexity)]
    fn parse_root_with_ts_inner(
        source: &'source str,
        source_text: Option<&'source SourceText>,
        filename: JsString,
        context: RootCompileContext,
        typescript: bool,
        _record_ts_erasure: bool,
    ) -> Result<(FunctionTree<'source>, TsEraseOutput), Error> {
        #[cfg(not(feature = "typescript"))]
        if typescript {
            return Err(Error::new(
                crate::engine::api::error::ErrorKind::Unsupported,
                "TypeScript compilation requires the `typescript` Cargo feature",
            ));
        }
        validate_source_length(source.len())?;
        let is_module = matches!(&context, RootCompileContext::Module);
        let (
            root_kind,
            inherited_strict,
            external_bindings,
            caller_profile,
            super_capabilities,
            arguments_forbidden,
        ) = match context {
            RootCompileContext::Script => (
                FunctionKind::Script,
                false,
                Vec::<EvalRootBinding<JsString>>::new().into_boxed_slice(),
                EvalCallerProfile {
                    scope_kinds: Box::new([]),
                    variable_target: EvalCallerVariableTarget::Global,
                },
                SuperCapabilities::NONE,
                false,
            ),
            RootCompileContext::Module => (
                FunctionKind::Module,
                true,
                Vec::<EvalRootBinding<JsString>>::new().into_boxed_slice(),
                EvalCallerProfile {
                    scope_kinds: Box::new([]),
                    variable_target: EvalCallerVariableTarget::StrictLocal,
                },
                SuperCapabilities::NONE,
                false,
            ),
            RootCompileContext::Eval(context) => {
                if !matches!(context.kind, EvalKind::Direct | EvalKind::Indirect) {
                    return Err(Error::internal(
                        "eval compiler received a non-eval root kind",
                    ));
                }
                if context.kind == EvalKind::Indirect
                    && (!context.bindings.is_empty()
                        || !context.caller_profile.scope_kinds.is_empty()
                        || context.caller_profile.variable_target
                            != EvalCallerVariableTarget::Global
                        || context.super_call_allowed
                        || context.super_allowed
                        || context.arguments_forbidden)
                {
                    return Err(Error::internal(
                        "indirect eval compiler received a caller environment",
                    ));
                }
                let super_capabilities = SuperCapabilities {
                    super_call_allowed: context.super_call_allowed,
                    super_allowed: context.super_allowed,
                }
                .validated()
                .map_err(|_| {
                    Error::internal("eval compiler permits super() without SuperProperty")
                })?;
                (
                    FunctionKind::Eval(context.kind),
                    context.kind == EvalKind::Direct && context.caller_strict,
                    context.bindings,
                    context.caller_profile,
                    super_capabilities,
                    context.arguments_forbidden,
                )
            }
        };
        // QuickJS enables Annex B HTML comments for every Script and Eval
        // parse, independently of strict mode. Module parsing keeps them
        // disabled (`allow_html_comments = !is_module`).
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
        // Resolution and lowering read these names back through `lookup`, so
        // the parser pre-interns them before any authored name can appear.
        let mut names = NameTable::new();
        for synthetic in [
            crate::engine::compiler::EVAL_RET_LOCAL_NAME,
            crate::engine::compiler::FINALLY_EVAL_RET_LOCAL_NAME,
            crate::engine::compiler::EVAL_VARIABLE_OBJECT_LOCAL_NAME,
            crate::engine::compiler::ARG_EVAL_VARIABLE_OBJECT_LOCAL_NAME,
            crate::engine::compiler::WITH_OBJECT_LOCAL_NAME,
            "arguments",
            crate::engine::compiler::pseudo_binding::THIS_LOCAL_NAME,
            crate::engine::compiler::pseudo_binding::NEW_TARGET_LOCAL_NAME,
            crate::engine::compiler::pseudo_binding::HOME_OBJECT_LOCAL_NAME,
            crate::engine::compiler::pseudo_binding::ACTIVE_FUNCTION_LOCAL_NAME,
        ] {
            names.intern(synthetic);
        }
        if is_module {
            names.intern(crate::engine::code::module::MODULE_IMPORT_META_BINDING_NAME);
            names.intern(crate::engine::code::module::MODULE_DEFAULT_BINDING_NAME);
        }
        let function_name = (!is_module).then(|| names.intern("<eval>"));
        let root_function = FunctionBuilder::new(
            None,
            root_kind,
            FunctionSourceInfo {
                span: source_span,
                definition: SourceOffset::try_from_usize(0)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name,
                private_name_binding: false,
                class_constructor: false,
                derived_class_constructor: false,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict: inherited_strict,
                super_capabilities,
            },
            &mut names,
        )?;
        #[cfg(feature = "typescript")]
        let mut ts_env = crate::engine::compiler::typescript::TsTypeEnv::default();
        #[cfg(not(feature = "typescript"))]
        let ts_env = crate::engine::compiler::typescript::TsTypeEnv::default();
        #[cfg(feature = "typescript")]
        if _record_ts_erasure {
            ts_env.erase_edits = Some(Vec::new());
        }
        let mut parser = Self {
            token_context: (
                lexer.context(),
                crate::engine::compiler::lexer::LexicalGoal::Div,
            ),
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
            module_declaration_export: ModuleDeclarationExport::None,
            module_declaration_export_target: None,
            functions: vec![root_function],
            typescript,
            ts_env,
        };
        if is_module {
            // QuickJS compiles every module root as an async function. The
            // separate module record bit records whether authored evaluation
            // can actually suspend; keeping the callable kind async here lets
            // top-level AwaitExpression and `for await` reuse the ordinary
            // async-function lowering and continuation machinery.
            parser.functions[0].execution_kind = BytecodeFunctionKind::Async;
            parser.functions[0].context.in_function_body = true;
            parser.functions[0].eval_caller_profile = caller_profile.clone();
        }
        if matches!(root_kind, FunctionKind::Eval(_)) {
            install_eval_external_bindings(
                &mut parser.functions[0],
                external_bindings,
                caller_profile,
                inherited_strict,
                &mut parser.names,
            )?;
        }
        let strict =
            inherited_strict || parser.directive_prologue_has_use_strict(inherited_strict)?;
        parser.relex_current_with_strict(strict)?;
        parser.functions[0].strict = strict;
        parser.functions[0].arguments_forbidden = arguments_forbidden;
        if is_module {
            parser.parse_module_body()?;
        } else {
            parser.parse_script_body()?;
        }
        #[cfg(feature = "typescript")]
        let erase_edits = parser.ts_env.erase_edits.take();
        let tree = FunctionTree {
            functions: parser
                .functions
                .into_iter()
                .map(FunctionBuilder::finish)
                .collect::<Result<_, _>>()?,
            names: parser.names,
            source: source_text.map_or_else(
                || std::borrow::Cow::Owned(SourceText::from_utf8(source)),
                std::borrow::Cow::Borrowed,
            ),
            filename,
            module: parser.module,
            pending_unsupported: parser.pending_unsupported,
            path_scratch: Vec::new(),
            ts_schemas: parser.ts_env.schemas,
            ts_oversized_interfaces: parser.ts_env.oversized_interfaces,
        };
        #[cfg(feature = "typescript")]
        return Ok((tree, erase_edits));
        #[cfg(not(feature = "typescript"))]
        Ok((tree, ()))
    }
}

#[cfg(feature = "typescript")]
type TsEraseOutput = Option<Vec<crate::engine::compiler::typescript::TsEraseEdit>>;
#[cfg(not(feature = "typescript"))]
type TsEraseOutput = ();

use crate::engine::api::error::ErrorKind;
use crate::engine::code::function::metadata::ClosureSource;
use crate::engine::code::function::metadata::ClosureVariable;
use crate::engine::code::function::metadata::ClosureVariableKind;
use crate::engine::code::function::metadata::ClosureVariableName;
use crate::engine::code::function::metadata::EvalScopeKind;
use crate::engine::compiler::ARG_EVAL_VARIABLE_OBJECT_LOCAL_NAME;
use crate::engine::compiler::EVAL_VARIABLE_OBJECT_LOCAL_NAME;
use crate::engine::compiler::WITH_OBJECT_LOCAL_NAME;
use crate::engine::compiler::model::bindings::BindingStorage;
use crate::engine::compiler::model::bindings::binding_kind_from_closure_flags;
use crate::engine::compiler::model::ir::function::FunctionIr;
use crate::engine::compiler::resolution::ensure_string_constant;
use crate::engine::compiler::resolution::push_closure_variable;

pub(in crate::engine::compiler) fn install_eval_external_bindings(
    function: &mut FunctionIr,
    bindings: Box<[EvalRootBinding<JsString>]>,
    caller_profile: EvalCallerProfile,
    caller_strict: bool,
    names: &mut NameTable,
) -> Result<(), Error> {
    let FunctionKind::Eval(kind) = function.kind else {
        return Err(Error::internal(
            "eval caller bindings escaped a synthetic eval root",
        ));
    };
    if kind == EvalKind::Indirect && !bindings.is_empty() {
        return Err(Error::internal(
            "indirect eval root received external caller bindings",
        ));
    }
    if !function.closure_variables.is_empty() || !function.external_bindings.is_empty() {
        return Err(Error::internal(
            "eval caller bindings were installed more than once",
        ));
    }
    if bindings.iter().any(|binding| {
        let Some(&scope_kind) = caller_profile.scope_kinds.get(usize::from(binding.scope)) else {
            return true;
        };
        (binding.is_catch_parameter && scope_kind != EvalScopeKind::Catch)
            || (binding.kind == ClosureVariableKind::WithObject)
                != (scope_kind == EvalScopeKind::With)
    }) || caller_profile
        .scope_kinds
        .iter()
        .enumerate()
        .any(|(scope, kind)| {
            *kind == EvalScopeKind::With
                && bindings
                    .iter()
                    .filter(|binding| usize::from(binding.scope) == scope)
                    .count()
                    != 1
        })
    {
        return Err(Error::internal(
            "eval caller bindings disagree with their scope profile",
        ));
    }
    let has_variable_object = bindings.iter().any(|binding| {
        matches!(
            binding.kind,
            ClosureVariableKind::EvalVariableObject | ClosureVariableKind::ArgEvalVariableObject
        )
    });
    match (caller_strict, caller_profile.variable_target) {
        (false, EvalCallerVariableTarget::Global) if !has_variable_object => {}
        (true, EvalCallerVariableTarget::StrictLocal) if kind == EvalKind::Direct => {}
        (false, EvalCallerVariableTarget::ExternalBinding(index))
            if bindings.get(usize::from(index)).is_some_and(|binding| {
                matches!(
                    binding.kind,
                    ClosureVariableKind::EvalVariableObject
                        | ClosureVariableKind::ArgEvalVariableObject
                ) && !binding.is_lexical
                    && !binding.is_const
                    && !binding.is_catch_parameter
            }) => {}
        _ => {
            return Err(Error::internal(
                "eval caller variable target is not authenticated",
            ));
        }
    }

    for (index, binding) in bindings.iter().enumerate() {
        let index = u16::try_from(index)
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many closure variables"))?;
        let name = String::from_utf16(&binding.name.utf16_units().collect::<Vec<_>>())
            .map_err(|_| Error::internal("eval caller binding name is not well formed"))?;
        let name = ensure_string_constant(function, JsString::try_from_utf8(&name)?)?;
        let descriptor = ClosureVariable {
            source: ClosureSource::EvalEnvironment(index),
            name: ClosureVariableName::Constant(name),
            is_lexical: binding.is_lexical,
            is_const: binding.is_const,
            kind: binding.kind,
        };
        let installed = push_closure_variable(function, descriptor)?;
        if installed != index {
            return Err(Error::internal(
                "eval caller closure indices are not contiguous",
            ));
        }
    }

    // Scope bindings are searched newest-first. Install outer-to-inner so the
    // innermost exact descriptor wins for duplicate names while every closure
    // slot remains available to publication validation. The
    // `<var>` remains unspellable source metadata, but it must still have a
    // binding identity in the synthetic root.  QuickJS relays the same hidden
    // closure VarRef when eval source itself contains a direct eval; retaining
    // it here lets that later call authenticate the exact variable target.
    for (index, binding) in bindings.iter().enumerate().rev() {
        let index = u16::try_from(index)
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many closure variables"))?;
        if binding.kind == ClosureVariableKind::EvalVariableObject
            && (binding.is_lexical
                || binding.is_const
                || binding.is_catch_parameter
                || binding.name.to_utf8_lossy() != EVAL_VARIABLE_OBJECT_LOCAL_NAME)
        {
            return Err(Error::internal(
                "eval variable object binding metadata is malformed",
            ));
        }
        if binding.kind == ClosureVariableKind::ArgEvalVariableObject
            && (binding.is_lexical
                || binding.is_const
                || binding.is_catch_parameter
                || binding.name.to_utf8_lossy() != ARG_EVAL_VARIABLE_OBJECT_LOCAL_NAME)
        {
            return Err(Error::internal(
                "argument eval variable object binding metadata is malformed",
            ));
        }
        if binding.kind == ClosureVariableKind::WithObject
            && (binding.is_lexical
                || binding.is_const
                || binding.is_catch_parameter
                || binding.name.to_utf8_lossy() != WITH_OBJECT_LOCAL_NAME)
        {
            return Err(Error::internal("with object binding metadata is malformed"));
        }
        let name = String::from_utf16(&binding.name.utf16_units().collect::<Vec<_>>())
            .map_err(|_| Error::internal("eval caller binding name is not well formed"))?;
        let name = names.intern(&name);
        let kind =
            binding_kind_from_closure_flags(binding.kind, binding.is_lexical, binding.is_const)
                .ok_or_else(|| Error::internal("eval caller binding flags are inconsistent"))?;
        let installed = function.add_binding(
            function.var_scope,
            function.var_scope,
            name,
            BindingStorage::External(index),
            kind,
            None,
        );
        function.bindings[installed.0].is_catch_parameter = binding.is_catch_parameter;
    }
    function.external_bindings = bindings.into_vec();
    function.eval_caller_profile = caller_profile;
    Ok(())
}
