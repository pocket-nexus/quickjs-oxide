//! Root compilation entry points: Script, Module, and Indirect Eval.

use crate::engine::api::error::Error;
use crate::engine::compiler::EvalCompileContext;
use crate::engine::compiler::hir::{
    EvalKind, ExecutionKind, FunctionHirOptions, FunctionKind, FunctionSourceInfo, HirTree,
    SuperCapabilities,
};
use crate::engine::compiler::lexer::{LexContext, Lexer, LexerOptions, LexicalGoal};
use crate::engine::compiler::module;
use crate::engine::compiler::names::NameTable;
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::{
    InMode, ModuleDeclarationExport, Parser, RootCompileContext,
};
use crate::engine::compiler::parser::diagnostics::lex_error;
use crate::engine::compiler::validate_source_length;
use crate::engine::value::JsString;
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
        Self::parse_root(
            source.carrier(),
            Some(source),
            filename,
            RootCompileContext::Script,
        )
    }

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

    pub(in crate::engine::compiler) fn parse_root(
        source: &'source str,
        source_text: Option<&'source SourceText>,
        filename: JsString,
        context: RootCompileContext,
    ) -> Result<HirTree<'source>, Error> {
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
        let root_function = FunctionBuilder::new(
            None,
            root_kind,
            FunctionSourceInfo {
                span: source_span,
                definition: SourceOffset::try_from_usize(0)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionHirOptions {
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
            },
            &mut names,
        )?;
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
        if is_module {
            parser.parse_module_body()?;
        } else {
            parser.parse_script_body()?;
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
}
