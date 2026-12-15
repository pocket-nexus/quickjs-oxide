//! Direct OXC AST to Stack IR lowering.
//!
//! This module deliberately shares the existing identifier resolution and
//! register lowering. OXC nodes emit the same IrOp operations as the QuickJS
//! parser; no statement/expression compatibility IR is introduced.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::code::bytecode::{Instruction, IteratorCallKind};
use crate::engine::code::function::metadata::FunctionKind as BytecodeFunctionKind;
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::ir::function::{
    FunctionIrOptions, FunctionKind, FunctionSourceInfo, ParentLink, SuperCapabilities,
};
use crate::engine::compiler::model::ir::{CallArguments, IdentifierAccess, IrConstant, IrOp};
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::{
    BreakControlKind, ModuleDeclarationExport, Parser, StatementCompletion,
};
use crate::engine::compiler::module;
use crate::engine::code::module::{
    MODULE_DEFAULT_BINDING_NAME, ModuleExportTarget, ModuleImportAttribute,
    ModuleImportAttributes, ModuleImportName, ModuleRequest, ModuleRequestIndex, ModuleStarExport,
};
use crate::engine::compiler::model::bindings::{
    BindingKind, BindingStorage, BindingId, IrAnnexBinding,
};
use crate::engine::compiler::model::scope::ScopeKind;
use crate::engine::value::{JsString, PrimitiveValue as Value};
use crate::engine::compiler::names::NameId;
use crate::source::{QuickJsSourceLocator, SourceLocation, SourceOffset, SourceSpan};
use tachyon_frontend::oxc::ast::ast::*;
use tachyon_frontend::oxc::span::GetSpan;

/// Role a class member plays in the class-definition protocol. The next
/// `lower_oxc_function` call consumes it: class constructors must be created
/// with their flags before the member body is lowered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum OxcClassFunctionRole {
    NotInClass,
    ClassMethod,
    BaseConstructor,
    DerivedConstructor,
    PrivateClassMethod,
}

impl Default for OxcClassFunctionRole {
    fn default() -> Self {
        Self::NotInClass
    }
}

/// Class aggregate-initializer bookkeeping, mirroring the old frontend's
/// ClassElementState. Initializer children are created lazily by the first
/// element that needs them.
#[derive(Clone, Debug, Default)]
struct OxcClassElementState {
    instance_initializer: Option<usize>,
    static_initializer: Option<usize>,
    instance_computed_count: usize,
    static_computed_count: usize,
}

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn lower_oxc_program(
        &mut self,
        program: &Program<'_>,
    ) -> Result<(), Error> {
        let strict = self.functions[0].strict
            || program
                .directives
                .iter()
                .any(|directive| directive.directive.as_str() == "use strict");
        self.functions[0].strict = strict;
        self.current_ir_mut().context.in_function_body = true;
        // Script and eval roots track the completion value through the
        // reserved cell; module roots (and any root without that cell) drop
        // expression values, matching QuickJS's module evaluation.
        let completion = if self.current_ir().eval_ret_local.is_some() {
            StatementCompletion::Eval
        } else {
            StatementCompletion::Discard
        };
        for directive in &program.directives {
            if strict && oxc_string_has_legacy_octal_escape(directive.expression.raw.as_deref()) {
                return Err(Error::syntax(
                    "octal escape sequences are not allowed in strict mode",
                    self.oxc_span(directive.span)?,
                ));
            }
            let string = JsString::try_from_utf8(directive.expression.value.as_str())?;
            self.emit_atom_string_at(string, self.oxc_offset(directive.span.start)?)?;
            match completion {
                StatementCompletion::Eval => {
                    if let Some(slot) = self.current_ir().eval_ret_local {
                        self.emit_instruction(Instruction::PutLocal(slot))?;
                    } else {
                        self.emit_instruction(Instruction::Drop)?;
                    }
                }
                StatementCompletion::Discard => {
                    self.emit_instruction(Instruction::Drop)?;
                }
            }
        }
        for statement in &program.body {
            self.lower_oxc_statement(statement, completion)?;
        }
        if self.current_ir().eval_ret_local.is_some() {
            self.emit_instruction(Instruction::GetLocal(
                self.current_ir().eval_ret_local.expect("checked above"),
            ))?;
        } else {
            self.emit_instruction(Instruction::Undefined)?;
        }
        self.emit_instruction(Instruction::Return)?;
        self.current_ir_mut().body_parsed = true;
        Ok(())
    }

    fn oxc_span(&self, span: tachyon_frontend::oxc::span::Span) -> Result<Span, Error> {
        fn location(source: &str, offset: u32) -> Result<SourceLocation, Error> {
            let point = QuickJsSourceLocator::new(source)
                .locate_byte_offset(offset as usize)
                .map_err(|error| Error::internal(error.to_string()))?;
            Ok(SourceLocation::new(
                offset as usize,
                point.line + 1,
                point.column + 1,
            ))
        }
        let source = self.lexer.source();
        Ok(SourceSpan::new(
            location(source, span.start)?,
            location(source, span.end)?,
        ))
    }

    fn oxc_offset(&self, offset: u32) -> Result<SourceOffset, Error> {
        SourceOffset::try_from_usize(offset as usize)
            .map_err(|error| Error::internal(error.to_string()))
    }
    /// Locate the literal async keyword before a function/arrow whose
    /// OXC span starts after its modifiers. QuickJS FunctionSourceInfo
    /// (span/definition/range) must point at the keyword itself, but
    /// OXC MethodDefinition spans start at the static modifier, and an
    /// inner Function span of a method starts at the open paren. The
    /// scan skips whitespace, line and block comments, and the static
    /// modifier, and demands an unescaped async word: an escaped
    /// backslash-u spelling is not the keyword.
    fn find_async_keyword(
        &self,
        span: tachyon_frontend::oxc::span::Span,
    ) -> Result<Option<tachyon_frontend::oxc::span::Span>, Error> {
        let source = self.lexer.source();
        let mut offset = span.start as usize;
        loop {
            // Skip whitespace.
            while source[offset..].starts_with(|c: char| c.is_whitespace()) {
                offset += source[offset..].chars().next().map_or(1, |c| c.len_utf8());
            }
            // Skip comments.
            if source[offset..].starts_with("/*") {
                let Some(end) = source[offset + 2..].find("*/") else {
                    return Err(Error::internal("unterminated comment before async keyword"));
                };
                offset += 2 + end + 2;
                continue;
            }
            if source[offset..].starts_with("//") {
                let end = source[offset..]
                    .find(|c: char| c == '\n' || c == '\r')
                    .unwrap_or(source.len() - offset);
                offset += end;
                continue;
            }
            // Skip the static modifier (class methods).
            if source[offset..].starts_with("static")
                && !source[offset + "static".len()..]
                    .starts_with(|c: char| {
                        c.is_ascii_alphanumeric() || c == '_' || c == '$'
                    })
            {
                offset += "static".len();
                continue;
            }
            break;
        }
        if source[offset..].starts_with("async")
            && !source[offset + "async".len()..]
                .starts_with(|c: char| {
                    c.is_ascii_alphanumeric() || c == '_' || c == '$'
                })
        {
            let start = offset as u32;
            Ok(Some(tachyon_frontend::oxc::span::Span::new(
                start,
                start + "async".len() as u32,
            )))
        } else {
            Ok(None)
        }
    }

    fn oxc_unsupported<T>(
        &self,
        span: tachyon_frontend::oxc::span::Span,
        name: &str,
    ) -> Result<T, Error> {
        Err(Error::unsupported(
            format!("OXC frontend does not support {name} yet"),
            self.oxc_span(span)?,
        ))
    }

    fn lower_oxc_statements(
        &mut self,
        statements: &[Statement<'_>],
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        for statement in statements {
            self.lower_oxc_statement(statement, completion)?;
        }
        Ok(())
    }

    fn lower_oxc_statement(
        &mut self,
        statement: &Statement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.oxc_check_lowering_stack(statement.span())?;
        match statement {
            Statement::EmptyStatement(_) | Statement::DebuggerStatement(_) => Ok(()),
            Statement::ExpressionStatement(statement) => {
                self.lower_oxc_expression(&statement.expression)?;
                match completion {
                    StatementCompletion::Eval => {
                        let local = self.current_ir().eval_ret_local.ok_or_else(|| {
                            Error::internal("OXC eval completion requested outside a script")
                        })?;
                        self.emit_instruction_at(
                            Instruction::PutLocal(local),
                            self.oxc_offset(statement.span.start)?,
                        )?;
                    }
                    StatementCompletion::Discard => {
                        self.emit_instruction(Instruction::Drop)?;
                    }
                }
                Ok(())
            }
            Statement::VariableDeclaration(declaration) => {
                self.lower_oxc_variable_declaration(declaration)
            }
            Statement::BlockStatement(block) => {
                if block.body.is_empty() {
                    return Ok(());
                }
                let scope =
                    self.push_scope(crate::engine::compiler::model::scope::ScopeKind::Block);
                let result = self.lower_oxc_statements(&block.body, completion);
                self.pop_scope(scope)?;
                result
            }
            Statement::IfStatement(statement) => {
                if completion == StatementCompletion::Eval
                    && let Some(eval_ret) = self.current_ir().eval_ret_local
                {
                    self.emit_instruction(Instruction::Undefined)?;
                    self.emit_instruction(Instruction::PutLocal(eval_ret))?;
                }
                let if_scope = self.push_scope(ScopeKind::If);
                let result = (|| {
                    self.lower_oxc_expression(&statement.test)?;
                    let otherwise = self.emit_instruction_at(
                        Instruction::IfFalse(u32::MAX),
                        self.oxc_offset(statement.span.start)?,
                    )?;
                    self.lower_oxc_statement(&statement.consequent, completion)?;
                    if let Some(alternate) = &statement.alternate {
                        let end = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        let alternate_start = self.current_ir().ops.len();
                        self.patch_jump(otherwise, alternate_start)?;
                        self.lower_oxc_statement(alternate, completion)?;
                        let end_target = self.current_ir().ops.len();
                        self.patch_jump(end, end_target)
                    } else {
                        let end = self.current_ir().ops.len();
                        self.patch_jump(otherwise, end)
                    }
                })();
                self.pop_scope(if_scope)?;
                result
            }
            Statement::WhileStatement(statement) => {
                if completion == StatementCompletion::Eval
                    && let Some(eval_ret) = self.current_ir().eval_ret_local
                {
                    self.emit_instruction(Instruction::Undefined)?;
                    self.emit_instruction(Instruction::PutLocal(eval_ret))?;
                }
                let entry = self.current_ir().context.stack_depth;
                let start = self.current_ir().ops.len();
                self.lower_oxc_expression(&statement.test)?;
                let exit = self.emit_instruction_at(
                    Instruction::IfFalse(u32::MAX),
                    self.oxc_offset(statement.span.start)?,
                )?;
                self.push_loop_control(entry, None);
                self.lower_oxc_statement(&statement.body, completion)?;
                self.emit_instruction(Instruction::Goto(start as u32))?;
                let control = self.pop_break_control()?;
                let end = self.current_ir().ops.len();
                self.patch_jump(exit, end)?;
                for jump in control.break_jumps {
                    self.patch_jump(jump, end)?;
                }
                for jump in control.continue_jumps {
                    self.patch_jump(jump, start)?;
                }
                Ok(())
            }
            Statement::DoWhileStatement(statement) => {
                if completion == StatementCompletion::Eval
                    && let Some(eval_ret) = self.current_ir().eval_ret_local
                {
                    self.emit_instruction(Instruction::Undefined)?;
                    self.emit_instruction(Instruction::PutLocal(eval_ret))?;
                }
                let entry = self.current_ir().context.stack_depth;
                let start = self.current_ir().ops.len();
                self.push_loop_control(entry, None);
                self.lower_oxc_statement(&statement.body, completion)?;
                let test = self.current_ir().ops.len();
                self.lower_oxc_expression(&statement.test)?;
                self.emit_instruction_at(
                    Instruction::IfTrue(start as u32),
                    self.oxc_offset(statement.span.start)?,
                )?;
                let control = self.pop_break_control()?;
                let end = self.current_ir().ops.len();
                for jump in control.break_jumps {
                    self.patch_jump(jump, end)?;
                }
                for jump in control.continue_jumps {
                    self.patch_jump(jump, test)?;
                }
                Ok(())
            }
            Statement::ThrowStatement(statement) => {
                self.lower_oxc_expression(&statement.argument)?;
                self.emit_instruction_at(
                    Instruction::Throw,
                    self.oxc_offset(statement.span.start)?,
                )?;
                Ok(())
            }
            Statement::ReturnStatement(statement) => {
                if self.current_ir().class_initializer_kind
                    == Some(crate::engine::code::function::metadata::ClassInitializerKind::StaticElements)
                {
                    return Err(Error::syntax(
                        "return in a static initializer block",
                        self.oxc_span(statement.span)?,
                    ));
                }
                if self.current_ir().eval_ret_local.is_some() {
                    return Err(Error::syntax(
                        "return not in a function",
                        self.oxc_span(statement.span)?,
                    ));
                }
                let statement_depth = self.current_ir().context.stack_depth;
                let has_value = statement.argument.is_some();
                if let Some(argument) = &statement.argument {
                    self.lower_oxc_expression(argument)?;
                } else {
                    self.emit_instruction(Instruction::Undefined)?;
                }
                let span = self.oxc_span(statement.span)?;
                self.emit_return_completion(span, has_value)?;
                self.current_ir_mut().context.stack_depth = statement_depth;
                Ok(())
            }
            Statement::FunctionDeclaration(function) => {
                self.lower_oxc_function_declaration(function)
            }
            Statement::ClassDeclaration(class) => self.lower_oxc_class(class, false),
            Statement::ForStatement(statement) => self.lower_oxc_for(statement, completion),
            Statement::ForInStatement(statement) => {
                self.lower_oxc_for_in(statement, completion)
            }
            Statement::ForOfStatement(statement) => {
                self.lower_oxc_for_of(statement, completion)
            }
            Statement::SwitchStatement(statement) => {
                self.lower_oxc_switch(statement, completion)
            }
            Statement::TryStatement(statement) => self.lower_oxc_try(statement, completion),
            Statement::BreakStatement(statement) => {
                let label = statement.label.as_ref().map(|l| self.names.intern(l.name.as_str()));
                self.lower_oxc_loop_jump(statement.span, false, label)
            }
            Statement::ContinueStatement(statement) => {
                let label = statement.label.as_ref().map(|l| self.names.intern(l.name.as_str()));
                self.lower_oxc_loop_jump(statement.span, true, label)
            }
            Statement::LabeledStatement(statement) => {
                if statement.label.name.as_str() == "await"
                    && self.current_ir().context.in_class_static_block
                {
                    return Err(Error::syntax(
                        "unexpected 'await' keyword",
                        self.oxc_span(statement.label.span)?,
                    ));
                }
                self.lower_oxc_labelled(statement, completion)
            }
            Statement::WithStatement(statement) => {
                if self.current_ir().strict {
                    return Err(Error::syntax(
                        "strict mode code cannot include a with statement",
                        self.oxc_span(statement.span)?,
                    ));
                }
                self.oxc_unsupported(statement.span(), "with statements")
            }
            Statement::ImportDeclaration(declaration) => {
                self.lower_oxc_import_declaration(declaration)
            }
            Statement::ExportNamedDeclaration(declaration) => {
                self.lower_oxc_export_named_declaration(declaration)
            }
            Statement::ExportDefaultDeclaration(declaration) => {
                self.lower_oxc_export_default_declaration(declaration)
            }
            Statement::ExportAllDeclaration(declaration) => {
                self.lower_oxc_export_all_declaration(declaration)
            }
            _ => self.oxc_unsupported(statement.span(), "this statement"),
        }
    }

    /// `import.meta` and `new.target`.
    fn lower_oxc_meta_property(&mut self, meta: &MetaProperty<'_>) -> Result<(), Error> {
        let span = self.oxc_span(meta.span)?;
        if meta.meta.name.as_str() == "new" && meta.property.name.as_str() == "target" {
            let mut cursor = Some(self.current_function);
            let allowed = loop {
                let Some(id) = cursor else {
                    break false;
                };
                let function = &self.functions[id];
                match function.kind {
                    FunctionKind::Ordinary | FunctionKind::Method => break true,
                    FunctionKind::Arrow => cursor = function.parent.map(|parent| parent.function),
                    FunctionKind::Eval(crate::engine::code::function::metadata::EvalKind::Direct) => {
                        let nt = self.names.intern(
                            crate::engine::compiler::pseudo_binding::NEW_TARGET_LOCAL_NAME,
                        );
                        break function
                            .binding_from_scope(function.var_scope, nt)
                            .is_some();
                    }
                    _ => break false,
                }
            };
            if !allowed {
                return Err(Error::syntax(
                    "new.target only allowed within functions",
                    span,
                ));
            }
            let name = self.oxc_pseudo_name(
                crate::engine::compiler::pseudo_binding::NEW_TARGET_LOCAL_NAME,
            );
            self.emit_identifier(name, span, IdentifierAccess::Get)?;
            return Ok(());
        }
        // import.meta resolves the module cell from any nesting depth, so the
        // guard tracks the compiled module, not the current function kind.
        if self.module.is_none() {
            return Err(Error::syntax(
                "import.meta is only valid in module code",
                span,
            ));
        }
        self.ensure_module_import_meta_binding()?;
        let scope = self.current_ir().context.current_scope;
        let span = self.current_ir_mut().operands.add_span(span)?;
        self.emit(IrOp::ImportMeta { span, scope })?;
        Ok(())
    }

    /// Module-body lexical registration, ported from the legacy
    /// `register_lexical_binding_in_scope` module branch: a declaration
    /// merges into an existing module binding only when that binding is a
    /// pure import cell (a module import followed by a declaration of the
    /// same name is a recorded collision, initialized by the link prelude).
    fn register_module_lexical_binding(
        &mut self,
        name: NameId,
        span: Span,
        is_const: bool,
    ) -> Result<(), Error> {
        if let Some(module_binding) = self
            .module
            .as_ref()
            .and_then(|module| module.binding_id(name))
        {
            let record = self
                .module
                .as_ref()
                .and_then(|module| module.binding(module_binding).ok())
                .ok_or_else(|| Error::internal("module lexical binding record is missing"))?;
            if record.declaration.is_some() || record.import.is_none() {
                return Err(Error::syntax(
                    "invalid redefinition of lexical identifier",
                    span,
                ));
            }
            let scope = self.current_ir().context.current_scope;
            let existing = self
                .current_ir()
                .binding_id_in_scope(scope, name)
                .ok_or_else(|| {
                    Error::internal("module import has no body-scope binding record")
                })?;
            if self.current_ir().bindings[existing.0].storage
                != BindingStorage::Module(module_binding)
            {
                return Err(Error::internal(
                    "module lexical collision resolved to different storage",
                ));
            }
            let binding = self
                .current_ir_mut()
                .bindings
                .get_mut(existing.0)
                .ok_or_else(|| Error::internal("module lexical binding moved"))?;
            binding.declaration_scope = scope;
            binding.declaration_span = Some(span);
            self.add_module_binding(
                name,
                module::ModuleDeclarationOrigin::Lexical { is_const },
            )?;
            self.export_module_declaration(name, module_binding, span)?;
            return Ok(());
        }
        let module_binding =
            self.add_module_binding(name, module::ModuleDeclarationOrigin::Lexical { is_const })?;
        let function = self.current_ir_mut();
        let scope = function.context.current_scope;
        function.ir.add_binding(
            scope,
            scope,
            name,
            BindingStorage::Module(module_binding),
            BindingKind::Lexical { is_const },
            Some(span),
        );
        self.export_module_declaration(name, module_binding, span)?;
        Ok(())
    }

    // === OXC module declaration lowering ===
    //
    // These functions drive the IrModule record restored in
    // `compiler::module`. The token parser's parse_module_* paths are their
    // semantic reference; spans come from OXC nodes instead of the lexer's
    // current-token positions.

    /// `import ...` / `import {...} from ...` declarations.
    fn lower_oxc_import_declaration(
        &mut self,
        declaration: &ImportDeclaration<'_>,
    ) -> Result<(), Error> {
        if declaration.phase.is_some() {
            return self.oxc_unsupported(declaration.span, "import phase specifiers");
        }
        if declaration.import_kind == ImportOrExportKind::Type {
            return self.oxc_unsupported(declaration.span, "type-only imports");
        }
        let request = self.add_oxc_module_request(
            &declaration.source,
            declaration.with_clause.as_deref(),
        )?;
        let mut imports: Vec<(module::ModuleBindingId, ModuleImportName)> = Vec::new();
        if let Some(specifiers) = &declaration.specifiers {
            for specifier in specifiers {
                match specifier {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(specifier) => {
                        let (name, span, diagnostic_span) =
                            self.oxc_module_local_binding_parts(&specifier.local)?;
                        let binding =
                            self.register_module_import_binding(name, span, diagnostic_span, false)?;
                        imports.push((binding, ModuleImportName::Name(JsString::from_static("default"))));
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(specifier) => {
                        let (name, span, diagnostic_span) =
                            self.oxc_module_local_binding_parts(&specifier.local)?;
                        let binding =
                            self.register_module_import_binding(name, span, diagnostic_span, true)?;
                        imports.push((binding, ModuleImportName::Namespace));
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(specifier) => {
                        let import_name = self.oxc_module_exported_name(&specifier.imported)?;
                        let (name, span, diagnostic_span) =
                            self.oxc_module_local_binding_parts(&specifier.local)?;
                        let binding =
                            self.register_module_import_binding(name, span, diagnostic_span, false)?;
                        imports.push((binding, ModuleImportName::Name(import_name)));
                    }
                }
            }
        }
        let module = self.module_ir_mut()?;
        module.imports.extend(
            imports
                .into_iter()
                .map(|(binding, import_name)| module::IrModuleImport {
                    request,
                    import_name,
                    binding,
                }),
        );
        Ok(())
    }

    /// `export` with a declaration, a clause, or a re-export clause.
    fn lower_oxc_export_named_declaration(
        &mut self,
        declaration: &ExportNamedDeclaration<'_>,
    ) -> Result<(), Error> {
        if declaration.export_kind == ImportOrExportKind::Type {
            return self.oxc_unsupported(declaration.span, "type-only exports");
        }
        if let Some(exported) = &declaration.declaration {
            return match exported {
                Declaration::VariableDeclaration(variable) => {
                    self.with_oxc_module_declaration_export(
                        ModuleDeclarationExport::Named,
                        |parser| parser.lower_oxc_variable_declaration(variable),
                    )
                }
                Declaration::FunctionDeclaration(function) => self
                    .lower_oxc_module_function_declaration(
                        function,
                        ModuleDeclarationExport::Named,
                    ),
                Declaration::ClassDeclaration(class) => self
                    .with_oxc_module_declaration_export(
                        ModuleDeclarationExport::Named,
                        |parser| parser.lower_oxc_class(class, false),
                    ),
                _ => self.oxc_unsupported(exported.span(), "this exported declaration"),
            };
        }
        match &declaration.source {
            Some(source) => {
                let request = self.add_oxc_module_request(source, declaration.with_clause.as_deref())?;
                for specifier in &declaration.specifiers {
                    // With a `from` clause the local position names the
                    // imported binding: an IdentifierName (including
                    // keywords such as `default`) or a string literal.
                    let import_name = self.oxc_module_exported_name(&specifier.local)?;
                    let export_name = self.oxc_module_exported_name(&specifier.exported)?;
                    let span = self.oxc_span(specifier.span)?;
                    self.module_ir_mut()?.add_indirect_export(
                        export_name,
                        ModuleExportTarget::Indirect {
                            request,
                            import_name: ModuleImportName::Name(import_name),
                        },
                        span,
                    )?;
                }
            }
            None => {
                for specifier in &declaration.specifiers {
                    // Without a `from` clause the local position is a real
                    // identifier reference in the current module.
                    let local_name = match &specifier.local {
                        ModuleExportName::IdentifierName(identifier) => {
                            self.names.intern(identifier.name.as_str())
                        }
                        ModuleExportName::IdentifierReference(identifier) => {
                            self.names.intern(identifier.name.as_str())
                        }
                        ModuleExportName::StringLiteral(_) => {
                            return Err(Error::syntax(
                                "identifier expected",
                                self.oxc_span(specifier.local.span())?,
                            ));
                        }
                    };
                    let export_name = self.oxc_module_exported_name(&specifier.exported)?;
                    let span = self.oxc_span(specifier.span)?;
                    self.module_ir_mut()?
                        .add_local_export(local_name, export_name, span)?;
                }
            }
        }
        Ok(())
    }

    /// `export default ...`: function/class declaration or expression form.
    fn lower_oxc_export_default_declaration(
        &mut self,
        declaration: &ExportDefaultDeclaration<'_>,
    ) -> Result<(), Error> {
        let export_span = self.oxc_span(declaration.span)?;
        let declaration_span = self.oxc_span(declaration.declaration.span())?;
        match &declaration.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => self
                .lower_oxc_module_function_declaration(function, ModuleDeclarationExport::Default),
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                self.lower_oxc_default_class_declaration(class, export_span, declaration_span)
            }
            _ => {
                let Some(expression) = declaration.declaration.as_expression() else {
                    return self.oxc_unsupported(
                        declaration.declaration.span(),
                        "this default export",
                    );
                };
                self.lower_oxc_expression(expression)?;
                if oxc_is_anonymous_function_definition(expression) {
                    let name = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::from_static("default"),
                    )))?;
                    self.emit_instruction_at(
                        Instruction::SetName(name),
                        self.oxc_offset(expression.span().start)?,
                    )?;
                }
                let default_name = self.pseudo_name(MODULE_DEFAULT_BINDING_NAME);
                let binding = if let Some(binding) = self.module_ir_mut()?.binding_id(default_name)
                {
                    binding
                } else {
                    self.register_lexical_binding(
                        default_name,
                        declaration_span,
                        declaration_span,
                        false,
                        false,
                    )?;
                    self.module_ir_mut()?.binding_id(default_name).ok_or_else(|| {
                        Error::internal("default module binding was not registered")
                    })?
                };
                self.emit_identifier(default_name, declaration_span, IdentifierAccess::Initialize)?;
                let actual_name = self.module_ir_mut()?.binding(binding)?.name;
                self.module_ir_mut()?.add_local_export(
                    actual_name,
                    JsString::from_static("default"),
                    export_span,
                )
            }
        }
    }

    /// `export * from ...` / `export * as name from ...`.
    fn lower_oxc_export_all_declaration(
        &mut self,
        declaration: &ExportAllDeclaration<'_>,
    ) -> Result<(), Error> {
        let request = self.add_oxc_module_request(
            &declaration.source,
            declaration.with_clause.as_deref(),
        )?;
        match &declaration.exported {
            Some(exported) => {
                // Pinned QuickJS 2026-06-04 accepts IdentifierName here,
                // including keywords, but deliberately does not accept a
                // StringLiteral.
                let ModuleExportName::IdentifierName(identifier) = exported else {
                    return Err(Error::syntax(
                        "identifier expected",
                        self.oxc_span(exported.span())?,
                    ));
                };
                let export_name = JsString::try_from_utf8(identifier.name.as_str())?;
                let span = self.oxc_span(identifier.span)?;
                self.module_ir_mut()?.add_indirect_export(
                    export_name,
                    ModuleExportTarget::Indirect {
                        request,
                        import_name: ModuleImportName::Namespace,
                    },
                    span,
                )
            }
            None => {
                self.module_ir_mut()?
                    .star_exports
                    .push(ModuleStarExport { request });
                Ok(())
            }
        }
    }

    /// Shared request registration for every module declaration: decodes the
    /// source string with the QuickJS string lexer (escapes and lone
    /// surrogate carriers included) and validates the `with` clause.
    fn add_oxc_module_request(
        &mut self,
        source: &StringLiteral<'_>,
        with_clause: Option<&WithClause<'_>>,
    ) -> Result<ModuleRequestIndex, Error> {
        let specifier = self.decode_oxc_string_literal(source.span)?;
        let attributes = match with_clause {
            None => ModuleImportAttributes::Absent,
            Some(clause) => {
                let mut attributes = Vec::new();
                for attribute in &clause.with_entries {
                    let key = match &attribute.key {
                        ImportAttributeKey::Identifier(identifier) => {
                            JsString::try_from_utf8(identifier.name.as_str())?
                        }
                        ImportAttributeKey::StringLiteral(literal) => {
                            self.decode_oxc_string_literal(literal.span)?
                        }
                    };
                    let value = self.decode_oxc_string_literal(attribute.value.span)?;
                    // QuickJS checks for the duplicate while the value token
                    // is current, after proving that it is a StringLiteral.
                    if attributes
                        .iter()
                        .any(|attribute: &ModuleImportAttribute| attribute.key == key)
                    {
                        let span = self.oxc_span(attribute.value.span)?;
                        return Err(Error::syntax("duplicate with key", span));
                    }
                    attributes.push(ModuleImportAttribute { key, value });
                }
                ModuleImportAttributes::Present(attributes.into_boxed_slice())
            }
        };
        let index = {
            let module = self.module_ir_mut()?;
            let index = u32::try_from(module.requested_modules.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many requested modules"))?;
            module.requested_modules.push(ModuleRequest {
                specifier,
                attributes,
            });
            ModuleRequestIndex(index)
        };
        Ok(index)
    }

    /// Local binding identifier of an import specifier. The diagnostic span
    /// reproduces QuickJS `add_import`'s current-token position, which the
    /// token parser observed only after advancing past the identifier.
    fn oxc_module_local_binding_parts(
        &mut self,
        identifier: &BindingIdentifier<'_>,
    ) -> Result<(NameId, Span, Span), Error> {
        let name = self.names.intern(identifier.name.as_str());
        let span = self.oxc_span(identifier.span)?;
        let diagnostic_span = self.next_significant_token_span(span)?;
        Ok((name, span, diagnostic_span))
    }

    /// Exported/imported name position: IdentifierName verbatim, or a string
    /// literal decoded with the QuickJS lexer and rejected on unpaired
    /// surrogates.
    fn oxc_module_exported_name(
        &mut self,
        name: &ModuleExportName<'_>,
    ) -> Result<JsString, Error> {
        match name {
            ModuleExportName::IdentifierName(identifier) => {
                Ok(JsString::try_from_utf8(identifier.name.as_str())?)
            }
            // IdentifierReference only appears at a local no-from clause
            // position; treat it as its plain name for the from-clause path,
            // where the grammar never produces it.
            ModuleExportName::IdentifierReference(identifier) => {
                Ok(JsString::try_from_utf8(identifier.name.as_str())?)
            }
            ModuleExportName::StringLiteral(literal) => {
                let span = self.oxc_span(literal.span)?;
                let decoded = self.decode_oxc_string_literal(literal.span)?;
                let units: Vec<u16> = decoded.utf16_units().collect();
                if String::from_utf16(&units).is_err() {
                    return Err(Error::syntax("contains unpaired surrogate", span));
                }
                Ok(JsString::try_from_utf16_slice(&units)?)
            }
        }
    }

    /// QuickJS diagnoses several module early errors from the token that
    /// follows the identifier (`invalid import binding`, module function
    /// redefinition headers). Reproduce that position by scanning the source
    /// forward past whitespace and comments.
    fn next_significant_token_span(&self, after: Span) -> Result<Span, Error> {
        let source = self.lexer.source();
        let mut offset = after.end.byte_offset;
        while offset < source.len() {
            let rest = &source[offset..];
            if let Some(character) = rest.chars().next() {
                if character.is_whitespace() {
                    offset += character.len_utf8();
                    continue;
                }
            }
            if rest.starts_with("//") {
                offset = rest
                    .find('\n')
                    .map(|index| offset + index + 1)
                    .unwrap_or(source.len());
                continue;
            }
            if rest.starts_with("/*") {
                offset += 2;
                offset = source[offset..]
                    .find("*/")
                    .map(|index| offset + index + 2)
                    .unwrap_or(source.len());
                continue;
            }
            break;
        }
        let point = QuickJsSourceLocator::new(source)
            .locate_byte_offset(offset)
            .map_err(|error| Error::internal(error.to_string()))?;
        let location = SourceLocation::new(offset, point.line + 1, point.column + 1);
        Ok(SourceSpan::new(location, location))
    }

    /// Decode a committed OXC string literal through the QuickJS lexer so
    /// escape sequences and lone-surrogate carriers match the token parser.
    fn decode_oxc_string_literal(
        &self,
        span: tachyon_frontend::oxc::span::Span,
    ) -> Result<JsString, Error> {
        let source = self.lexer.source();
        let point = QuickJsSourceLocator::new(source)
            .locate_byte_offset(span.start as usize)
            .map_err(|error| Error::internal(error.to_string()))?;
        let position = SourceLocation::new(span.start as usize, point.line + 1, point.column + 1);
        let decoded = self
            .lexer
            .decode_string_literal(position)
            .map_err(|error| {
                let span = self.oxc_span(span).unwrap_or_default();
                Error::new(ErrorKind::Syntax, error.to_string()).with_span(span)
            })?;
        JsString::try_from_utf16_slice(&decoded.utf16)
            .map_err(|error| Error::internal(error.to_string()))
    }

    /// Module-level `function` declaration lowering, shared by the plain
    /// statement path and both export forms. Ported from the legacy
    /// `parse_module_function_declaration`: the declaration publishes a
    /// link-time initializer instead of body bytecode.
    fn lower_oxc_module_function_declaration(
        &mut self,
        function: &Function<'_>,
        export: ModuleDeclarationExport,
    ) -> Result<(), Error> {
        if !matches!(self.current_ir().kind, FunctionKind::Module) {
            return Err(Error::internal(
                "module function declaration escaped the module root",
            ));
        }
        let source_name = function
            .id
            .as_ref()
            .map(|identifier| -> Result<(NameId, Span), Error> {
                Ok((
                    self.names.intern(identifier.name.as_str()),
                    self.oxc_span(identifier.span)?,
                ))
            })
            .transpose()?;
        let (name, declaration_span) = match source_name {
            Some((name, span)) => (name, span),
            None => (
                self.pseudo_name(MODULE_DEFAULT_BINDING_NAME),
                self.oxc_span(function.span)?,
            ),
        };
        // Module code is strict: a `yield`-named function declaration is
        // rejected the same way as in strict script code.
        if function.id.as_ref().is_some_and(|id| id.name.as_str() == "yield") {
            return Err(Error::syntax("function name expected", declaration_span));
        }
        // QuickJS reports the redefinition from the token that follows the
        // function name (the parameter list header).
        let redefinition_span = match &function.id {
            Some(identifier) => {
                self.next_significant_token_span(self.oxc_span(identifier.span)?)?
            }
            None => declaration_span,
        };
        // QuickJS checks only the first same-named module-global record and
        // rejects it when that record was declared at this exact scope level.
        // This is deliberately source- and scope-ordered: a later `var` may
        // reuse an earlier function cell, while a `var` first declared in a
        // nested block does not reject a later Program-level function
        // (`js_parse_function_decl2`, JS_EVAL_TYPE_MODULE, including its
        // pinned `XXX: should check scope chain` behavior).
        if source_name.is_some()
            && self
                .current_ir()
                .binding_id_from_scope(self.current_ir().context.current_scope, name)
                .is_some_and(|(_, binding)| {
                    let binding = &self.current_ir().bindings[binding.0];
                    if binding.declaration_scope != self.current_ir().context.current_scope {
                        return false;
                    }
                    let BindingStorage::Module(module_binding) = binding.storage else {
                        return true;
                    };
                    self.module
                        .as_ref()
                        .and_then(|module| module.bindings.get(module_binding.0))
                        .and_then(|binding| binding.declaration_scope)
                        .is_some_and(|scope| scope == self.current_ir().context.current_scope)
                })
        {
            return Err(Error::syntax(
                "invalid redefinition of global identifier in module code",
                redefinition_span,
            ));
        }
        let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
        let inferred_name = if source_name.is_none() {
            let name = self.add_constant(IrConstant::Primitive(Value::String(
                JsString::from_static("default"),
            )))?;
            Some(name)
        } else {
            None
        };
        let first_declaration = self
            .module
            .as_ref()
            .and_then(|module| module.binding_id(name))
            .and_then(|binding| self.module.as_ref()?.binding(binding).ok())
            .is_some_and(|binding| binding.declaration.is_none());
        let binding = self.add_module_binding(
            name,
            module::ModuleDeclarationOrigin::Function {
                constant,
                inferred_name,
            },
        )?;
        if let Some(existing) = self
            .current_ir()
            .binding_in_scope(self.current_ir().var_scope, name)
        {
            if first_declaration {
                let declaration_scope = self.current_ir().context.current_scope;
                let binding_record = self
                    .current_ir_mut()
                    .bindings
                    .iter_mut()
                    .find(|candidate| {
                        candidate.name == name
                            && candidate.storage == BindingStorage::Module(binding)
                    })
                    .ok_or_else(|| Error::internal("module function binding moved"))?;
                binding_record.declaration_scope = declaration_scope;
                binding_record.declaration_span = Some(declaration_span);
            } else if existing.storage != BindingStorage::Module(binding) {
                return Err(Error::internal(
                    "module function resolved to different storage",
                ));
            }
        } else {
            let function_record = self.current_ir_mut();
            function_record.ir.add_binding(
                function_record.ir.var_scope,
                function_record.context.current_scope,
                name,
                BindingStorage::Module(binding),
                BindingKind::Normal,
                Some(declaration_span),
            );
        }
        if export != ModuleDeclarationExport::None {
            let export_name = match export {
                ModuleDeclarationExport::None => unreachable!(),
                ModuleDeclarationExport::Named => {
                    JsString::try_from_utf8(self.names.name(name))?
                }
                ModuleDeclarationExport::Default => JsString::from_static("default"),
            };
            self.module_ir_mut()?
                .add_local_export(name, export_name, declaration_span)?;
        }
        Ok(())
    }

    /// `export default class`: QuickJS treats this as a class expression
    /// initializing the `*default*` cell. The authored class name stays a
    /// class-local binding; the runtime class name is the authored name or
    /// `"default"` for anonymous classes.
    fn lower_oxc_default_class_declaration(
        &mut self,
        class: &Class<'_>,
        export_span: Span,
        declaration_span: Span,
    ) -> Result<(), Error> {
        let default_name = self.pseudo_name(MODULE_DEFAULT_BINDING_NAME);
        let binding = if let Some(binding) = self.module_ir_mut()?.binding_id(default_name) {
            binding
        } else {
            self.register_lexical_binding(
                default_name,
                declaration_span,
                declaration_span,
                false,
                false,
            )?;
            self.module_ir_mut()?.binding_id(default_name).ok_or_else(|| {
                Error::internal("default module binding was not registered")
            })?
        };
        let display_name = match &class.id {
            Some(identifier) => JsString::try_from_utf8(identifier.name.as_str())?,
            None => JsString::from_static("default"),
        };
        self.lower_oxc_class_named(class, true, display_name)?;
        self.emit_identifier(default_name, declaration_span, IdentifierAccess::Initialize)?;
        let actual_name = self.module_ir_mut()?.binding(binding)?.name;
        self.module_ir_mut()?.add_local_export(
            actual_name,
            JsString::from_static("default"),
            export_span,
        )
    }

    fn lower_oxc_loop_jump(
        &mut self,
        statement: tachyon_frontend::oxc::span::Span,
        is_continue: bool,
        label: Option<NameId>,
    ) -> Result<(), Error> {
        let label_text = label.map(|id| self.names.name(id).to_owned());
        let target = self
            .current_ir()
            .context
            .break_controls
            .iter()
            .rposition(|control| match label_text.as_deref() {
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
            return Err(Error::syntax(
                if label_text.is_some() {
                    "break/continue label not found"
                } else if is_continue {
                    "continue must be inside loop"
                } else {
                    "break must be inside loop or switch"
                },
                self.oxc_span(statement)?,
            ));
        };
        let source_depth = self.current_ir().context.stack_depth;
        let current_scope = self.current_ir().context.current_scope;
        let (target_scope, entry_depth, crossed_controls) = {
            let controls = &self.current_ir().context.break_controls;
            let target_control = &controls[target];
            let crossed_controls = controls[target + 1..]
                .iter()
                .enumerate()
                .rev()
                .map(|(offset, control)| {
                    (
                        target + 1 + offset,
                        control.kind,
                        control.scope,
                        control.drop_count,
                    )
                })
                .collect::<Vec<_>>();
            (
                target_control.scope,
                target_control.entry_depth,
                crossed_controls,
            )
        };
        let mut cleanup_scope = current_scope;
        for (control_index, control_kind, control_scope, drop_count) in crossed_controls {
            self.emit_scope_closures(cleanup_scope, control_scope)?;
            cleanup_scope = control_scope;
            match control_kind {
                BreakControlKind::TryFinally => {
                    if drop_count != 1 {
                        return Err(Error::internal(
                            "try/finally control has the wrong catch-marker depth",
                        ));
                    }
                    self.emit_instruction(Instruction::DropCatch)?;
                    self.emit_instruction(Instruction::Undefined)?;
                    let gosub = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                    self.current_ir_mut().context.break_controls[control_index]
                        .finally_gosubs
                        .push(gosub);
                    self.emit_instruction(Instruction::Drop)?;
                }
                BreakControlKind::FinallyBody => {
                    if drop_count != 2 {
                        return Err(Error::internal(
                            "finally-body control has the wrong cleanup depth",
                        ));
                    }
                    // The typed return-address value is at TOS and must never
                    // pass through the ordinary JavaScript-value Drop path.
                    self.emit_instruction(Instruction::DropGosub)?;
                    self.emit_instruction(Instruction::Drop)?;
                }
                BreakControlKind::ForOf | BreakControlKind::DestructuringIterator => {
                    if drop_count != 3 {
                        return Err(Error::internal(
                            "iterator control has the wrong record depth",
                        ));
                    }
                    self.emit_instruction(Instruction::IteratorClose)?;
                }
                BreakControlKind::ForOfAssignmentFragment => {
                    return Err(Error::internal(
                        "break/continue crossed a for-of assignment fragment",
                    ));
                }
                BreakControlKind::RegularStatement
                | BreakControlKind::Loop
                | BreakControlKind::ForIn
                | BreakControlKind::Switch => {
                    for _ in 0..drop_count {
                        self.emit_instruction(Instruction::Drop)?;
                    }
                }
            }
        }
        self.emit_scope_closures(cleanup_scope, target_scope)?;
        self.require_stack_depth(entry_depth, "break/continue cleanup")?;
        let jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let control = self
            .current_ir_mut()
            .context
            .break_controls
            .get_mut(target)
            .ok_or_else(|| Error::internal("break control disappeared while emitting jump"))?;
        if is_continue {
            control.continue_jumps.push(jump);
        } else {
            control.break_jumps.push(jump);
        }
        // The emitted jump is terminal, but lowering continues linearly so
        // a later case body or ordinary unreachable statement must retain the
        // enclosing control's fallthrough stack shape.
        self.current_ir_mut().context.stack_depth = source_depth;
        Ok(())
    }

    fn lower_oxc_labelled(
        &mut self,
        statement: &tachyon_frontend::oxc::ast::ast::LabeledStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::parser::context::{BreakControlContext, BreakControlKind};
        let label_str = statement.label.name.as_str().to_owned();
        if self
            .current_ir()
            .context
            .break_controls
            .iter()
            .any(|control| control.label_name.as_deref() == Some(label_str.as_str()))
        {
            return Err(Error::syntax(
                "duplicate label name",
                self.oxc_span(statement.label.span)?,
            ));
        }
        let entry_depth = self.current_ir().context.stack_depth;
        let scope = self.current_ir().context.current_scope;

        // For loops: set pending_label so push_loop_control picks it up
        match &statement.body {
            Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_)
            | Statement::ForStatement(_)
            | Statement::ForInStatement(_)
            | Statement::ForOfStatement(_) => {
                self.pending_label = Some(label_str);
                return self.lower_oxc_statement(&statement.body, completion);
            }
            _ => {}
        }

        // Non-loop labelled block: push a RegularStatement control so "break label" can find it
        let function = self.current_ir_mut();
        function.context.break_controls.push(BreakControlContext {
            kind: BreakControlKind::RegularStatement,
            label_name: Some(label_str),
            scope,
            entry_depth: entry_depth,
            drop_count: 0,
            break_jumps: Vec::new(),
            continue_jumps: Vec::new(),
            finally_gosubs: Vec::new(),
        });

        let result = if let Statement::FunctionDeclaration(function) = &statement.body {
            if self.current_ir().context.current_scope == self.current_ir().body_scope {
                if matches!(self.current_ir().kind, FunctionKind::Script) {
                    self.lower_oxc_program_labelled_function_declaration(function)
                } else {
                    let block_scope = self.push_scope(ScopeKind::Block);
                    let res = self.lower_oxc_function_declaration(function);
                    self.pop_scope(block_scope)?;
                    res
                }
            } else {
                self.lower_oxc_function_declaration(function)
            }
        } else {
            self.lower_oxc_statement(&statement.body, completion)
        };

        let control = self.current_ir_mut().context.break_controls.pop()
            .expect("labelled block control");
        let end = self.current_ir().ops.len();
        for jump in control.break_jumps {
            self.patch_jump(jump, end)?;
        }
        result
    }


    fn lower_oxc_template_literal(
        &mut self,
        template: &TemplateLiteral<'_>,
    ) -> Result<(), Error> {
        let quasis = &template.quasis;
        let expressions = &template.expressions;
        let head = &quasis[0];
        let head_cooked = head
            .value
            .cooked
            .as_deref()
            .ok_or_else(|| {
                Error::syntax(
                    "malformed escape sequence in string literal",
                    self.oxc_span(head.span).unwrap_or_default(),
                )
            })?;
        self.emit_atom_string(JsString::try_from_utf8(head_cooked)?)?;
        if head.tail {
            return Ok(());
        }

        let concat_key = self.add_constant(IrConstant::Primitive(Value::String(
            JsString::from_static("concat"),
        )))?;
        self.emit_instruction(Instruction::GetField2(concat_key))?;
        let mut argument_count: u32 = 0;
        for (i, expression) in expressions.iter().enumerate() {
            self.lower_oxc_expression(expression)?;
            argument_count += 1;
            let quasi = &quasis[i + 1];
            let quasi_cooked = quasi.value.cooked.as_deref().ok_or_else(|| {
                Error::syntax(
                    "malformed escape sequence in string literal",
                    self.oxc_span(quasi.span).unwrap_or_default(),
                )
            })?;
            if !quasi_cooked.is_empty() {
                self.emit_atom_string(JsString::try_from_utf8(quasi_cooked)?)?;
                argument_count += 1;
            }
        }
        self.emit(IrOp::TemplateCall {
            argument_count,
            method: true,
        })?;
        Ok(())
    }

    fn lower_oxc_tagged_template(
        &mut self,
        tagged: &TaggedTemplateExpression<'_>,
    ) -> Result<(), Error> {
        let mut unwrapped_tag = &tagged.tag;
        while let Expression::ParenthesizedExpression(paren) = unwrapped_tag {
            unwrapped_tag = &paren.expression;
        }
        let method = matches!(
            unwrapped_tag,
            Expression::StaticMemberExpression(_) | Expression::ComputedMemberExpression(_)
        );
        self.lower_oxc_expression(&tagged.tag)?;
        if method {
            let last = self
                .current_ir()
                .ops
                .len()
                .checked_sub(1)
                .ok_or_else(|| Error::internal("tagged template member emitted no operation"))?;
            match &mut self.current_ir_mut().ops[last].op {
                IrOp::Bytecode(Instruction::GetField(key)) => {
                    let key = *key;
                    self.current_ir_mut().ops[last].op =
                        IrOp::Bytecode(Instruction::GetField2(key));
                }
                IrOp::Bytecode(Instruction::GetArrayEl) => {
                    self.current_ir_mut().ops[last].op = IrOp::Bytecode(Instruction::GetArrayEl2);
                }
                IrOp::Bytecode(Instruction::GetSuperValue) => {
                    self.current_ir_mut().ops[last].op =
                        IrOp::Bytecode(Instruction::GetSuperValueForCall);
                }
                _ => {
                    return Err(Error::internal(
                        "tagged template member did not end in a member read",
                    ));
                }
            }
            self.current_ir_mut().context.stack_depth += 1;
        }
        let mut cooked = Vec::with_capacity(tagged.quasi.quasis.len());
        let mut raw = Vec::with_capacity(tagged.quasi.quasis.len());
        for quasi in &tagged.quasi.quasis {
            cooked.push(match quasi.value.cooked.as_deref() {
                Some(s) => Some(JsString::try_from_utf8(s)?),
                None => None,
            });
            raw.push(JsString::try_from_utf8(quasi.value.raw.as_str())?);
        }
        let site = self.add_constant(IrConstant::TemplateObject(Box::new(
            crate::engine::compiler::model::ir::TemplateSite { cooked, raw },
        )))?;
        self.emit(IrOp::PushConstant(site))?;
        for expression in &tagged.quasi.expressions {
            self.lower_oxc_expression(expression)?;
        }
        let argument_count = (1 + tagged.quasi.expressions.len()) as u32;
        self.emit_at(
            IrOp::TemplateCall {
                argument_count,
                method,
            },
            self.oxc_offset(tagged.span.start)?,
        )?;
        Ok(())
    }

    fn lower_oxc_for(
        &mut self,
        statement: &ForStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        if completion == StatementCompletion::Eval
            && let Some(eval_ret) = self.current_ir().eval_ret_local
        {
            self.emit_instruction(Instruction::Undefined)?;
            self.emit_instruction(Instruction::PutLocal(eval_ret))?;
        }
        // QuickJS scopes every classic for head: lexical bindings live in a
        // For scope with a per-iteration cell, detached before the first
        // test and closed after the body.
        let outer_scope = self.current_ir().context.current_scope;
        let scope = self.push_scope(ScopeKind::For);
        if let Some(init) = &statement.init {
            if let ForStatementInit::VariableDeclaration(declaration) = init {
                self.lower_oxc_variable_declaration(declaration)?;
            } else if let Some(expression) = init.as_expression() {
                self.lower_oxc_expression(expression)?;
                self.emit_instruction(Instruction::Drop)?;
            }
            self.emit_scope_closures(scope, outer_scope)?;
        }
        let entry = self.current_ir().context.stack_depth;
        let start = self.current_ir().ops.len();
        let exit = if let Some(test) = &statement.test {
            self.lower_oxc_expression(test)?;
            Some(self.emit_instruction(Instruction::IfFalse(u32::MAX))?)
        } else {
            None
        };
        self.push_loop_control(entry, None);
        self.lower_oxc_statement(&statement.body, completion)?;
        self.emit_scope_closures(scope, outer_scope)?;
        let update = self.current_ir().ops.len();
        if let Some(update_expression) = &statement.update {
            self.lower_oxc_expression(update_expression)?;
            self.emit_instruction(Instruction::Drop)?;
        }
        self.emit_instruction(Instruction::Goto(start as u32))?;
        let control = self.pop_break_control()?;
        let end = self.current_ir().ops.len();
        if let Some(exit) = exit {
            self.patch_jump(exit, end)?;
        }
        for jump in control.break_jumps {
            self.patch_jump(jump, end)?;
        }
        for jump in control.continue_jumps {
            self.patch_jump(jump, update)?;
        }
        self.pop_scope(scope)?;
        Ok(())
    }


    fn lower_oxc_for_in(
        &mut self,
        statement: &ForInStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.lower_oxc_for_in_of(
            true,
            false,
            statement.span,
            &statement.left,
            &statement.right,
            &statement.body,
            completion,
        )
    }

    fn lower_oxc_for_of(
        &mut self,
        statement: &ForOfStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.lower_oxc_for_in_of(
            false,
            statement.r#await,
            statement.span,
            &statement.left,
            &statement.right,
            &statement.body,
            completion,
        )
    }

    /// Lower for-in/for-await-for-of with QuickJS's precompiled assignment
    /// fragment: the head assignment code is emitted before the enumerated
    /// expression, then skipped on first entry; each `done == false` edge
    /// jumps back into it with the yielded value above the retained record.
    fn lower_oxc_for_in_of(
        &mut self,
        is_for_in: bool,
        is_for_await: bool,
        span: tachyon_frontend::oxc::span::Span,
        left: &ForStatementLeft<'_>,
        right: &Expression<'_>,
        body: &Statement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        if is_for_await && is_for_in {
            return Err(Error::syntax(
                "'for await' loop should be used with 'of'",
                self.oxc_span(span)?,
            ));
        }
        if completion == StatementCompletion::Eval
            && let Some(eval_ret) = self.current_ir().eval_ret_local
        {
            self.emit_instruction(Instruction::Undefined)?;
            self.emit_instruction(Instruction::PutLocal(eval_ret))?;
        }
        let entry_depth = self.current_ir().context.stack_depth;
        let outer_scope = self.current_ir().context.current_scope;
        let retained_slots = if is_for_in { 1 } else { 3 };
        let label_name = self.pending_label.take();
        let scope = self.push_scope(ScopeKind::For);
        let expression_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let assignment_target = self.current_ir().ops.len();
        // ForInNext supplies `enum, value`; ForOfNext supplies the retained
        // three-slot iterator record plus `value` on this edge.
        self.current_ir_mut().context.stack_depth = entry_depth + retained_slots + 1;
        if !is_for_in {
            self.push_for_of_assignment_fragment_control(entry_depth)?;
        }
        self.lower_oxc_for_in_of_lhs_assign(left, is_for_in)?;
        self.require_stack_depth(entry_depth + retained_slots, "for-in/of assignment target")?;
        if !is_for_in {
            self.pop_for_of_assignment_fragment_control(entry_depth)?;
        }
        let body_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let expression_target = self.current_ir().ops.len();
        self.patch_jump(expression_jump, expression_target)?;
        self.current_ir_mut().context.stack_depth = entry_depth;
        self.lower_oxc_expression(right)?;
        self.emit_scope_closures(scope, outer_scope)?;
        self.emit_instruction(match (is_for_in, is_for_await) {
            (true, false) => Instruction::ForInStart,
            (false, false) => Instruction::ForOfStart,
            (false, true) => Instruction::ForAwaitOfStart,
            (true, true) => {
                return Err(Error::internal("for-await retained a for-in iterator"));
            }
        })?;
        let record_depth = entry_depth + retained_slots;
        self.require_stack_depth(record_depth, "for-in/of iterator start")?;
        let next_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let body_target = self.current_ir().ops.len();
        self.patch_jump(body_jump, body_target)?;
        self.current_ir_mut().context.stack_depth = record_depth;
        if is_for_in {
            self.push_for_in_control(entry_depth, label_name, outer_scope)?;
        } else {
            self.push_for_of_control(entry_depth, label_name, outer_scope)?;
        }
        self.lower_oxc_statement(body, completion)?;
        self.require_stack_depth(record_depth, "for-in/of body")?;
        self.emit_scope_closures(scope, outer_scope)?;
        let next_target = self.current_ir().ops.len();
        self.patch_jump(next_jump, next_target)?;
        match (is_for_in, is_for_await) {
            (true, false) => {
                self.emit_instruction(Instruction::ForInNext)?;
            }
            (false, false) => {
                self.emit_instruction(Instruction::ForOfNext(0))?;
            }
            (false, true) => {
                self.emit_instruction(Instruction::ForAwaitOfNext)?;
                self.emit_instruction(Instruction::Await)?;
                self.emit_instruction(Instruction::IteratorGetValueDone)?;
            }
            (true, true) => {
                return Err(Error::internal("for-await advanced a for-in iterator"));
            }
        }
        // done == false: jump into the assignment fragment with the value.
        let assignment_jump = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(assignment_jump, assignment_target)?;
        // A completed enumeration contributes undefined above its retained
        // record. Natural exhaustion removes it and shares the break tail.
        self.emit_instruction(Instruction::Drop)?;
        let break_target = self.current_ir().ops.len();
        if is_for_in {
            self.emit_instruction(Instruction::Drop)?;
        } else {
            self.emit_instruction(Instruction::IteratorClose)?;
        }
        self.require_stack_depth(entry_depth, "for-in/of close")?;
        let control = self.pop_break_control()?;
        let expected_control = if is_for_in {
            (BreakControlKind::ForIn, 1)
        } else {
            (BreakControlKind::ForOf, 3)
        };
        if (control.kind, control.drop_count) != expected_control {
            return Err(Error::internal("for-in/of control stack is unbalanced"));
        }
        for jump in control.continue_jumps {
            self.patch_jump(jump, next_target)?;
        }
        for jump in control.break_jumps {
            self.patch_jump(jump, break_target)?;
        }
        self.pop_scope(scope)?;
        Ok(())
    }

    /// Lower the assignment fragment target. TOS is the iterated value;
    /// every arm consumes it and leaves the retained record below intact.
    fn lower_oxc_for_in_of_lhs_assign(
        &mut self,
        left: &ForStatementLeft<'_>,
        is_for_in: bool,
    ) -> Result<(), Error> {
        match left {
            ForStatementLeft::VariableDeclaration(decl) => {
                let declarator = match decl.declarations.first() {
                    Some(d) => d,
                    None => return Ok(()),
                };
                if let Some(init) = &declarator.init {
                    let is_sloppy_var_ident = is_for_in
                        && !self.current_ir().strict
                        && decl.kind == VariableDeclarationKind::Var
                        && matches!(declarator.id.kind, BindingPatternKind::BindingIdentifier(_));
                    if !is_sloppy_var_ident {
                        let loop_kind = if is_for_in { "in" } else { "of" };
                        return Err(Error::syntax(
                            format!("a declaration in the head of a for-{loop_kind} loop can't have an initializer"),
                            self.oxc_span(init.span())?,
                        ));
                    }
                }
                match &declarator.id.kind {
                    BindingPatternKind::BindingIdentifier(id) => {
                        let name = self.names.intern(id.name.as_str());
                        let span = self.oxc_span(id.span)?;
                        match decl.kind {
                            VariableDeclarationKind::Var => {
                                self.register_var_binding(name, span, span)?;
                                self.emit_identifier(name, span, IdentifierAccess::Put)?;
                            }
                            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                                let is_const = decl.kind == VariableDeclarationKind::Const;
                                self.register_lexical_binding(
                                    name, span, span, is_const, false,
                                )?;
                                self.emit_identifier(
                                    name,
                                    span,
                                    IdentifierAccess::Initialize,
                                )?;
                            }
                            VariableDeclarationKind::Using
                            | VariableDeclarationKind::AwaitUsing => {
                                self.oxc_unsupported(decl.span, "using in for-in/of")?;
                            }
                        }
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        match decl.kind {
                            VariableDeclarationKind::Var => {
                                self.lower_oxc_binding_pattern(&declarator.id, false, false)?;
                            }
                            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                                let is_const = decl.kind == VariableDeclarationKind::Const;
                                self.lower_oxc_binding_pattern(&declarator.id, true, is_const)?;
                            }
                            VariableDeclarationKind::Using
                            | VariableDeclarationKind::AwaitUsing => {
                                self.oxc_unsupported(decl.span, "using in for-in/of")?;
                            }
                        }
                    }
                    _ => {
                        self.oxc_unsupported(decl.span, "this for-in/of binding pattern")?;
                    }
                }
            }
            ForStatementLeft::AssignmentTargetIdentifier(id) => {
                let name = self.names.intern(id.name.as_str());
                let span = self.oxc_span(id.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Put)?;
            }
            ForStatementLeft::ObjectAssignmentTarget(pat) => {
                self.lower_oxc_object_assignment_target(pat)?;
            }
            ForStatementLeft::ArrayAssignmentTarget(pat) => {
                self.lower_oxc_array_assignment_target(pat)?;
            }
            ForStatementLeft::StaticMemberExpression(member) => {
                if self.oxc_is_super_expression(&member.object) {
                    let span = self.oxc_span(member.span)?;
                    self.lower_oxc_super_base(span)?;
                    let key = JsString::try_from_utf8(member.property.name.as_str())?;
                    self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                    self.emit_instruction(Instruction::Rot4Left)?;
                    self.emit_instruction(Instruction::PutSuperValue)?;
                } else {
                    // stack: ... value obj  ->  obj value  ->  PutField
                    self.lower_oxc_expression(&member.object)?;
                    self.emit_instruction(Instruction::Insert2)?;
                    self.emit_instruction(Instruction::Drop)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(member.property.name.as_str())?,
                    )))?;
                    self.emit_instruction(Instruction::PutField(key))?;
                }
            }
            ForStatementLeft::ComputedMemberExpression(member) => {
                if self.oxc_is_super_expression(&member.object) {
                    let span = self.oxc_span(member.span)?;
                    self.lower_oxc_super_base(span)?;
                    self.lower_oxc_expression(&member.expression)?;
                    self.emit_instruction(Instruction::Rot4Left)?;
                    self.emit_instruction(Instruction::PutSuperValue)?;
                } else {
                    // stack: ... value obj key -> obj value key -> obj key value
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&member.expression)?;
                    self.emit_instruction(Instruction::Perm3)?;
                    self.emit_instruction(Instruction::Insert2)?;
                    self.emit_instruction(Instruction::Drop)?;
                    self.emit_instruction(Instruction::PutArrayEl)?;
                }
            }
            _ => {
                self.oxc_unsupported(left.span(), "complex lhs in for-in/of")?;
            }
        }
        Ok(())
    }

    // Switch layout:
    //   <discriminant>                                  ; entry+1
    //   [tests] for each case with test:
    //     Dup; <test>; StrictEq; IfFalse(next); Goto(body_i)
    //   Goto(default_body || end)
    //   [bodies in case order, fall-through]
    //   [end] Drop discriminant
    fn lower_oxc_switch(
        &mut self,
        statement: &SwitchStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        if completion == StatementCompletion::Eval
            && let Some(eval_ret) = self.current_ir().eval_ret_local
        {
            self.emit_instruction(Instruction::Undefined)?;
            self.emit_instruction(Instruction::PutLocal(eval_ret))?;
        }
        let entry_depth = self.current_ir().context.stack_depth;
        self.lower_oxc_expression(&statement.discriminant)?;
        let switch_depth = entry_depth + 1;
        self.require_stack_depth(switch_depth, "switch discriminant")?;
        let scope = self.push_scope(ScopeKind::Switch);
        self.push_switch_control(switch_depth, None)?;

        let mut seen_default = false;
        for case in &statement.cases {
            if case.test.is_none() {
                if seen_default {
                    return Err(Error::syntax(
                        "duplicate default",
                        self.oxc_span(case.span)?,
                    ));
                }
                seen_default = true;
            }
        }
        let n_cases = statement.cases.len();
        let mut test_positions = Vec::new(); // (case_idx, start_op, if_false_op, goto_op)
        for (i, case) in statement.cases.iter().enumerate() {
            let Some(test) = &case.test else { continue };
            let start = self.current_ir().ops.len();
            self.emit_instruction(Instruction::Dup)?;
            self.lower_oxc_expression(test)?;
            self.emit_instruction(Instruction::StrictEq)?;
            let if_false = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            let goto_body = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            test_positions.push((i, start, if_false, goto_body));
        }
        let default_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        let mut body_starts = Vec::new();
        for case in statement.cases.iter() {
            body_starts.push(self.current_ir().ops.len());
            for stmt in case.consequent.iter() {
                self.lower_oxc_statement(stmt, completion)?;
            }
        }

        let end = self.current_ir().ops.len();

        // Patch IfFalse(i) -> next test start or default_jump
        for (pos, i) in test_positions.iter().enumerate() {
            let (_, _, if_false, _) = *i;
            let target = if pos + 1 < test_positions.len() {
                test_positions[pos + 1].1
            } else {
                default_jump
            };
            self.patch_jump(if_false, target)?;
        }
        // Patch Goto(body_i) -> body_starts[case_idx]
        for (case_idx, _, _, goto_body) in test_positions.iter() {
            self.patch_jump(*goto_body, body_starts[*case_idx])?;
        }
        // Patch default_jump -> default body or end
        let default_target = statement
            .cases
            .iter()
            .position(|c| c.test.is_none())
            .map(|di| body_starts[di])
            .unwrap_or(end);
        self.patch_jump(default_jump, default_target)?;

        let ctrl = self.pop_break_control()?;
        if !ctrl.continue_jumps.is_empty() {
            return Err(Error::internal("switch received a continue jump"));
        }
        for jump in ctrl.break_jumps {
            self.patch_jump(jump, end)?;
        }
        self.emit_instruction(Instruction::Drop)?;
        self.require_stack_depth(entry_depth, "switch tail")?;
        self.pop_scope(scope)?;
        Ok(())
    }

    fn lower_oxc_try(
        &mut self,
        statement: &TryStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        let entry_depth = self.current_ir().context.stack_depth;
        let has_catch = statement.handler.is_some();
        let has_finally = statement.finalizer.is_some();
        if !has_catch && !has_finally {
            return Err(Error::internal("OXC try has neither catch nor finally"));
        }

        let catch_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
        self.push_break_control(BreakControlKind::TryFinally, None, entry_depth + 1, 1);
        let block_scope = self.push_scope(ScopeKind::Block);
        self.lower_oxc_statements(&statement.block.body, completion)?;
        self.pop_scope(block_scope)?;
        self.require_stack_depth(entry_depth + 1, "try block")?;
        let try_control = self.pop_break_control()?;
        if try_control.kind != BreakControlKind::TryFinally {
            return Err(Error::internal("try block lost its finally control"));
        }
        let mut finally_gosubs = try_control.finally_gosubs;

        self.emit_instruction(Instruction::DropCatch)?;
        self.emit_instruction(Instruction::Undefined)?;
        finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
        self.emit_instruction(Instruction::Drop)?;
        let mut end_jumps = vec![self.emit_instruction(Instruction::Goto(u32::MAX))?];

        // A catch target receives the thrown value where the catch marker had
        // lived. Restore that exceptional stack shape before lowering the
        // otherwise-linear handler code.
        self.current_ir_mut().context.stack_depth = entry_depth + 1;

        if let Some(handler) = &statement.handler {
            let catch_scope = self.push_scope(ScopeKind::Catch);
            self.current_ir_mut().ops.push(crate::engine::compiler::model::ir::SpannedIrOp {
                op: IrOp::PrepareCatchScope(catch_scope),
                pc_site: None,
            });
            // The jump skips the Catch-scope EnterScope while still using
            // that scope's statically allocated bindings.
            let catch_target = self.current_ir().ops.len() - 1;
            self.patch_jump(catch_jump, catch_target)?;

            if let Some(parameter) = &handler.param {
                match &parameter.pattern.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let span = self.oxc_span(identifier.span)?;
                        if self.current_ir().strict
                            && matches!(identifier.name.as_str(), "eval" | "arguments")
                        {
                            let end_span = self.oxc_span(tachyon_frontend::oxc::span::Span::new(
                                identifier.span.end,
                                identifier.span.end,
                            ))?;
                            return Err(Error::syntax(
                                "invalid variable name in strict mode",
                                end_span,
                            ));
                        }
                        let name = self.names.intern(identifier.name.as_str());
                        self.register_lexical_binding(name, span, span, false, false)?;
                        let binding = self.current_ir().binding_id_in_scope(catch_scope, name)
                            .ok_or_else(|| Error::internal("catch binding missing"))?;
                        self.current_ir_mut().bindings[binding.0].is_catch_parameter = true;
                        self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        // Destructuring catch: the exception value is on TOS.
                        self.lower_oxc_binding_pattern(&parameter.pattern, true, false)?;
                    }
                    BindingPatternKind::AssignmentPattern(_) => {
                        return self.oxc_unsupported(
                            parameter.pattern.span(),
                            "assignment pattern catch parameter",
                        );
                    }
                }
            } else {
                // Optional catch binding: discard the exception before the
                // catch body installs its own protection marker.
                self.emit_instruction(Instruction::Drop)?;
            }

            let catch2_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
            self.push_break_control(BreakControlKind::TryFinally, None, entry_depth + 1, 1);
            let catch_body_scope = self.push_scope(ScopeKind::Block);
            self.lower_oxc_statements(&handler.body.body, completion)?;
            self.require_stack_depth(entry_depth + 1, "catch block")?;
            let catch_control = self.pop_break_control()?;
            if catch_control.kind != BreakControlKind::TryFinally {
                return Err(Error::internal("catch block lost its finally control"));
            }
            finally_gosubs.extend(catch_control.finally_gosubs);
            self.pop_scope(catch_body_scope)?;
            self.pop_scope(catch_scope)?;

            self.emit_instruction(Instruction::DropCatch)?;
            self.emit_instruction(Instruction::Undefined)?;
            finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
            self.emit_instruction(Instruction::Drop)?;
            end_jumps.push(self.emit_instruction(Instruction::Goto(u32::MAX))?);

            // A throw from the catch body bypasses its normal LeaveScope. This
            // deliberately preserves QuickJS's captured catch-cell lifetime
            // quirk rather than synthesizing exception-path CloseLocal ops.
            let catch2_target = self.current_ir().ops.len();
            self.patch_jump(catch2_jump, catch2_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 1;
            finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
            self.emit_instruction(Instruction::Throw)?;
        } else {
            // A try-finally handler retains the exception as the pending
            // value; the subroutine returns to the following rethrow.
            let catch_target = self.current_ir().ops.len();
            self.patch_jump(catch_jump, catch_target)?;
            finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
            self.emit_instruction(Instruction::Throw)?;
        }

        let finally_target = self.current_ir().ops.len();
        for gosub in finally_gosubs {
            self.patch_jump(gosub, finally_target)?;
        }

        // Every call enters with a pending value plus the Gosub return address.
        self.current_ir_mut().context.stack_depth = entry_depth + 2;
        let saved_eval_completion = if statement.finalizer.is_some() {
            if let Some(eval_ret) = self.current_ir().eval_ret_local {
                let saved = self.functions[self.current_function].add_synthetic_local(
                    crate::engine::compiler::model::bindings::SyntheticLocalKind::FinallySavedEvalCompletion,
                    &mut self.names,
                )?;
                self.emit_instruction(Instruction::GetLocal(eval_ret))?;
                self.emit_instruction(Instruction::PutLocal(saved))?;
                self.emit_instruction(Instruction::Undefined)?;
                self.emit_instruction(Instruction::PutLocal(eval_ret))?;
                Some((eval_ret, saved))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(finalizer) = &statement.finalizer {
            self.push_break_control(BreakControlKind::FinallyBody, None, entry_depth + 2, 2);
            let finally_scope = self.push_scope(ScopeKind::Block);
            self.lower_oxc_statements(&finalizer.body, completion)?;
            self.require_stack_depth(entry_depth + 2, "finally block")?;
            let finally_control = self.pop_break_control()?;
            if finally_control.kind != BreakControlKind::FinallyBody
                || !finally_control.finally_gosubs.is_empty()
            {
                return Err(Error::internal("finally body control is malformed"));
            }
            self.pop_scope(finally_scope)?;
        }
        if let Some((eval_ret, saved)) = saved_eval_completion {
            self.emit_instruction(Instruction::GetLocal(saved))?;
            self.emit_instruction(Instruction::PutLocal(eval_ret))?;
        }
        // Even a catch-only try owns an empty Ret subroutine: abrupt
        // break/continue/return edges can therefore be emitted while the
        // lowering is still unaware whether a source finally clause follows.
        self.emit_instruction(Instruction::Ret)?;

        let end_target = self.current_ir().ops.len();
        for jump in end_jumps {
            self.patch_jump(jump, end_target)?;
        }
        self.current_ir_mut().context.stack_depth = entry_depth;
        Ok(())
    }

    fn lower_oxc_variable_declaration(
        &mut self,
        declaration: &VariableDeclaration<'_>,
    ) -> Result<(), Error> {
        let is_const = declaration.kind == VariableDeclarationKind::Const;
        let lexical = !matches!(
            declaration.kind,
            VariableDeclarationKind::Var
                | VariableDeclarationKind::Using
                | VariableDeclarationKind::AwaitUsing
        );
        for declarator in &declaration.declarations {
            match &declarator.id.kind {
                BindingPatternKind::BindingIdentifier(identifier) => {
                    let name = self.names.intern(identifier.name.as_str());
                    let span = self.oxc_span(identifier.span)?;
                    if lexical {
                        self.register_lexical_binding(name, span, span, is_const, false)?;
                    } else {
                        self.register_var_binding(name, span, span)?;
                    }
                    if let Some(initializer) = &declarator.init {
                        self.lower_oxc_expression(initializer)?;
                        if oxc_is_anonymous_function_definition(initializer) {
                            let name_const = self.add_constant(IrConstant::Primitive(
                                Value::String(JsString::try_from_utf8(identifier.name.as_str())?),
                            ))?;
                            self.emit_instruction(Instruction::SetName(name_const))?;
                        }
                        self.emit_identifier_at(
                            name,
                            span,
                            if lexical {
                                IdentifierAccess::Initialize
                            } else {
                                IdentifierAccess::Put
                            },
                            self.oxc_offset(declarator.span.start)?,
                        )?;
                    } else if is_const {
                        return Err(Error::syntax(
                            "missing initializer for const variable",
                            span,
                        ));
                    } else if lexical {
                        self.emit_instruction(Instruction::Undefined)?;
                        self.emit_identifier_at(
                            name,
                            span,
                            IdentifierAccess::Initialize,
                            self.oxc_offset(declarator.span.start)?,
                        )?;
                    }
                    // A `var` without an initializer emits nothing: the
                    // module link prologue (or a local's implicit undefined)
                    // provides the value, matching the token parser.
                }
                BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                    // Push the RHS value
                    if let Some(initializer) = &declarator.init {
                        self.lower_oxc_expression(initializer)?;
                    } else if is_const {
                        let span = self.oxc_span(declarator.id.span())?;
                        return Err(Error::syntax(
                            "missing initializer for const destructuring",
                            span,
                        ));
                    } else {
                        self.emit_instruction(Instruction::Undefined)?;
                    }
                    // TOS = rhs value; lower_oxc_binding_pattern consumes it
                    self.lower_oxc_binding_pattern(&declarator.id, lexical, is_const)?;
                }
                _ => {
                    return self.oxc_unsupported(declarator.span(), "this binding pattern");
                }
            }
        }
        Ok(())
    }


    // ─── Binding-pattern lowering ────────────────────────────────────────────
    //
    // These helpers consume the TOS value and emit bindings for all names
    // in a pattern.  For object patterns the source stays on the stack until
    // all named properties have been extracted; for array patterns we open an
    // inner iterator with ForOfStart so that skipped elements, rest and
    // close-on-throw work correctly.
    //
    // Calling convention:
    //   Before:   ... value
    //   After:    ...           (value is consumed)

    /// Object assignment target: ({ a, b: c, ...rest } = rhs)
    ///
    /// Stack before: ... value
    /// Stack after:  ... (value consumed, all targets assigned)
    /// `yield` (and `await` inside modules) lexes as a keyword in strict
    /// code, so it cannot serve as an assignment target identifier there.
    fn check_strict_reserved_target(&mut self, name: &str, span: tachyon_frontend::oxc::span::Span) -> Result<(), Error> {
        if self.current_ir().strict && name == "yield" {
            return Err(Error::syntax(
                "unexpected token in expression: 'yield'",
                self.oxc_span(span)?,
            ));
        }
        Ok(())
    }

    fn lower_oxc_object_assignment_target(
        &mut self,
        obj: &ObjectAssignmentTarget<'_>,
    ) -> Result<(), Error> {
        // Phase 1: assign all named properties.
        for property in &obj.properties {
            match property {
                AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id_prop) => {
                    // { foo } = x  or  { foo = default } = x
                    self.check_strict_reserved_target(
                        id_prop.binding.name.as_str(),
                        id_prop.binding.span,
                    )?;
                    let name = self.names.intern(id_prop.binding.name.as_str());
                    let span = self.oxc_span(id_prop.binding.span)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(id_prop.binding.name.as_str())?,
                    )))?;
                    // stack: ... obj
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::GetField(key))?;
                    // stack: ... obj value
                    if let Some(default_expr) = &id_prop.init {
                        // apply default
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
                        let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                        self.emit_instruction(Instruction::Drop)?;
                        self.lower_oxc_expression(default_expr)?;
                        let after = self.current_ir().ops.len();
                        self.patch_jump(skip, after)?;
                    }
                    // assign
                    self.emit_identifier(name, span, IdentifierAccess::Put)?;
                }
                AssignmentTargetProperty::AssignmentTargetPropertyProperty(prop_prop) => {
                    // { key: target } = x  (maybe computed)
                    if prop_prop.computed {
                        self.emit_instruction(Instruction::Dup)?;
                        let key_expr = prop_prop.name.as_expression()
                            .ok_or_else(|| Error::internal("computed assignment target key"))?;
                        self.lower_oxc_expression(key_expr)?;
                        self.emit_instruction(Instruction::GetArrayEl)?;
                    } else {
                        let key_str = match &prop_prop.name {
                            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
                            PropertyKey::StringLiteral(s) => s.value.as_str().to_owned(),
                            PropertyKey::NumericLiteral(n) => n.raw.as_deref().unwrap_or("0").to_owned(),
                            _ => return self.oxc_unsupported(prop_prop.span, "this assignment target key"),
                        };
                        let key = self.add_constant(IrConstant::Primitive(Value::String(
                            JsString::try_from_utf8(&key_str)?,
                        )))?;
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::GetField(key))?;
                    }
                    // stack: ... obj value_or_default
                    self.lower_oxc_assignment_target_maybe_default(&prop_prop.binding)?;
                }
            }
        }
        if let Some(rest) = &obj.rest {
            // rest.target is an AssignmentTarget
            let n = 0u16; // no excluded keys tracked for assignment targets
            self.emit_instruction(Instruction::ArrayFrom(n))?;
            self.emit_instruction(Instruction::Object)?;
            self.emit_instruction(Instruction::CopyDataPropertiesExcluded {
                target_depth: 0,
                source_depth: 2,
                excluded_depth: 1,
            })?;
            self.emit_instruction(Instruction::Nip)?;
            self.emit_instruction(Instruction::Nip)?;
            // stack: ... rest_obj
            self.lower_oxc_assignment_target(&rest.target)?;
        } else {
            self.emit_instruction(Instruction::Drop)?;
        }
        Ok(())
    }

    /// Array assignment target: ([a, , b, ...rest] = rhs)
    ///
    /// Stack before: ... value
    /// Stack after:  ... (value consumed)
    fn lower_oxc_array_assignment_target(
        &mut self,
        arr: &ArrayAssignmentTarget<'_>,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        self.emit_instruction(Instruction::ForOfStart)?;
        self.push_destructuring_iterator_control()?;

        for element in &arr.elements {
            // record -> record, value, done. The done flag drops first; the
            // value stays (undefined when the iterator finished), so a
            // default applies uniformly to both hole and exhausted cases.
            self.emit_instruction(Instruction::ForOfNext(0))?;
            self.emit_instruction(Instruction::Drop)?;
            match element {
                None => {
                    self.emit_instruction(Instruction::Drop)?;
                }
                Some(elem) => {
                    self.lower_oxc_assignment_target_maybe_default_consume(elem)?;
                }
            }
        }

        if let Some(rest) = &arr.rest {
            self.emit_instruction(Instruction::ArrayFrom(0))?;
            self.emit_instruction(Instruction::PushI32(0))?;
            let loop_top = self.current_ir().ops.len();
            self.emit_instruction(Instruction::ForOfNext(2))?;
            let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // done == true: value is undefined.
            self.emit_instruction(Instruction::Drop)?;
            let exit_loop = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            let has_val_target = self.current_ir().ops.len();
            self.patch_jump(has_val, has_val_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 5;
            self.emit_instruction(Instruction::DefineArrayEl)?;
            self.emit_instruction(Instruction::Inc)?;
            self.emit_instruction(Instruction::Goto(loop_top as u32))?;
            let after_loop = self.current_ir().ops.len();
            self.patch_jump(exit_loop, after_loop)?;
            // record, rest array, index
            self.current_ir_mut().context.stack_depth = entry_depth + 4;
            self.emit_instruction(Instruction::Drop)?; // drop index
            // record + rest array: bind the rest target against the array so
            // the record stays the top stack region for the close below.
            self.current_ir_mut().context.stack_depth = entry_depth + 3;
            self.lower_oxc_assignment_target(&rest.target)?;
            // The exhausted record remains alone on TOS.
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        } else {
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        }
        // entry_depth counted the destructured source value; the pattern
        // consumed it, leaving one slot less than on entry.
        self.require_stack_depth(entry_depth.wrapping_sub(1), "array assignment pattern")?;
        Ok(())
    }

    /// Assign TOS value to an AssignmentTargetMaybeDefault (consuming TOS).
    fn lower_oxc_assignment_target_maybe_default_consume(
        &mut self,
        target: &AssignmentTargetMaybeDefault<'_>,
    ) -> Result<(), Error> {
        match target {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(def) => {
                self.emit_instruction(Instruction::Dup)?;
                self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
                let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                self.emit_instruction(Instruction::Drop)?;
                self.lower_oxc_expression(&def.init)?;
                let after = self.current_ir().ops.len();
                self.patch_jump(skip, after)?;
                self.lower_oxc_assignment_target(&def.binding)?;
            }
            other => {
                // Simple assignment target (identifier or member)
                let target = other.as_simple_assignment_target()
                    .ok_or_else(|| Error::internal("non-simple assignment target in pattern"))?;
                match target {
                    SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                        self.check_strict_reserved_target(id.name.as_str(), id.span)?;
                        let name = self.names.intern(id.name.as_str());
                        let span = self.oxc_span(id.span)?;
                        self.emit_identifier(name, span, IdentifierAccess::Put)?;
                    }
                    SimpleAssignmentTarget::StaticMemberExpression(m) => {
                        if self.oxc_is_super_expression(&m.object) {
                            let span = self.oxc_span(m.span)?;
                            self.lower_oxc_super_base(span)?;
                            let key = JsString::try_from_utf8(m.property.name.as_str())?;
                            self.emit_atom_string_at(key, self.oxc_offset(m.span.start)?)?;
                            self.emit_instruction(Instruction::Rot4Left)?;
                            self.emit_instruction(Instruction::PutSuperValue)?;
                        } else {
                            self.lower_oxc_expression(&m.object)?;
                            self.emit_instruction(Instruction::Swap)?;
                            let key = self.add_constant(IrConstant::Primitive(Value::String(
                                JsString::try_from_utf8(m.property.name.as_str())?,
                            )))?;
                            self.emit_instruction(Instruction::PutField(key))?;
                        }
                    }
                    SimpleAssignmentTarget::ComputedMemberExpression(m) => {
                        if self.oxc_is_super_expression(&m.object) {
                            let span = self.oxc_span(m.span)?;
                            self.lower_oxc_super_base(span)?;
                            self.lower_oxc_expression(&m.expression)?;
                            self.emit_instruction(Instruction::Rot4Left)?;
                            self.emit_instruction(Instruction::PutSuperValue)?;
                        } else {
                            self.lower_oxc_expression(&m.object)?;
                            self.lower_oxc_expression(&m.expression)?;
                            self.emit_instruction(Instruction::Perm3)?;
                            self.emit_instruction(Instruction::Swap)?;
                            self.emit_instruction(Instruction::PutArrayEl)?;
                        }
                    }
                    SimpleAssignmentTarget::PrivateFieldExpression(m) => {
                        self.lower_oxc_expression(&m.object)?;
                        self.emit_instruction(Instruction::Swap)?;
                        let name = self.names.intern(m.field.name.as_str());
                        let span = self.oxc_span(m.field.span)?;
                        let scope = self.current_ir().context.current_scope;
                        let span_idx = self.current_ir_mut().operands.add_span(span)?;
                        self.emit(IrOp::PrivateField {
                            name,
                            span: span_idx,
                            scope,
                            access: crate::engine::compiler::model::ir::PrivateFieldAccess::Put,
                        })?;
                    }
                    _ => {
                        return self.oxc_unsupported(target.span(), "this destructuring assignment target");
                    }
                }
            }
        }
        Ok(())
    }

    /// Assign TOS value to an AssignmentTarget, consuming TOS.
    fn lower_oxc_assignment_target(
        &mut self,
        target: &AssignmentTarget<'_>,
    ) -> Result<(), Error> {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.check_strict_reserved_target(id.name.as_str(), id.span)?;
                let name = self.names.intern(id.name.as_str());
                let span = self.oxc_span(id.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Put)?;
            }
            AssignmentTarget::ObjectAssignmentTarget(obj) => {
                self.lower_oxc_object_assignment_target(obj)?;
            }
            AssignmentTarget::ArrayAssignmentTarget(arr) => {
                self.lower_oxc_array_assignment_target(arr)?;
            }
            AssignmentTarget::StaticMemberExpression(m) => {
                if self.oxc_is_super_expression(&m.object) {
                    let span = self.oxc_span(m.span)?;
                    self.lower_oxc_super_base(span)?;
                    let key = JsString::try_from_utf8(m.property.name.as_str())?;
                    self.emit_atom_string_at(key, self.oxc_offset(m.span.start)?)?;
                    self.emit_instruction(Instruction::Rot4Left)?;
                    self.emit_instruction(Instruction::PutSuperValue)?;
                } else {
                    self.lower_oxc_expression(&m.object)?;
                    self.emit_instruction(Instruction::Swap)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(m.property.name.as_str())?,
                    )))?;
                    self.emit_instruction(Instruction::PutField(key))?;
                }
            }
            AssignmentTarget::ComputedMemberExpression(m) => {
                if self.oxc_is_super_expression(&m.object) {
                    let span = self.oxc_span(m.span)?;
                    self.lower_oxc_super_base(span)?;
                    self.lower_oxc_expression(&m.expression)?;
                    self.emit_instruction(Instruction::Rot4Left)?;
                    self.emit_instruction(Instruction::PutSuperValue)?;
                } else {
                    self.lower_oxc_expression(&m.object)?;
                    self.lower_oxc_expression(&m.expression)?;
                    self.emit_instruction(Instruction::Perm3)?;
                    self.emit_instruction(Instruction::Swap)?;
                    self.emit_instruction(Instruction::PutArrayEl)?;
                }
            }
            AssignmentTarget::PrivateFieldExpression(m) => {
                self.lower_oxc_expression(&m.object)?;
                self.emit_instruction(Instruction::Swap)?;
                let name = self.names.intern(m.field.name.as_str());
                let span = self.oxc_span(m.field.span)?;
                let scope = self.current_ir().context.current_scope;
                let span_idx = self.current_ir_mut().operands.add_span(span)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::Put,
                })?;
            }
            other => {
                return self.oxc_unsupported(other.span(), "this assignment target type");
            }
        }
        Ok(())
    }

    /// Handle a property value that is an AssignmentTargetMaybeDefault where
    /// TOS = extracted value. Consumes TOS.
    fn lower_oxc_assignment_target_maybe_default(
        &mut self,
        target: &AssignmentTargetMaybeDefault<'_>,
    ) -> Result<(), Error> {
        self.lower_oxc_assignment_target_maybe_default_consume(target)
    }

    /// Recursively collect (name-string, span) pairs bound by a pattern.
    fn collect_bound_names(
        &mut self,
        pattern: &BindingPattern<'_>,
        out: &mut Vec<(String, tachyon_frontend::oxc::span::Span)>,
    ) -> Result<(), Error> {
        match &pattern.kind {
            BindingPatternKind::BindingIdentifier(id) => {
                out.push((id.name.as_str().to_owned(), id.span));
            }
            BindingPatternKind::ObjectPattern(obj) => {
                for prop in &obj.properties {
                    self.collect_bound_names(&prop.value, out)?;
                }
                if let Some(rest) = &obj.rest {
                    self.collect_bound_names(&rest.argument, out)?;
                }
            }
            BindingPatternKind::ArrayPattern(arr) => {
                for el in arr.elements.iter().flatten() {
                    self.collect_bound_names(el, out)?;
                }
                if let Some(rest) = &arr.rest {
                    self.collect_bound_names(&rest.argument, out)?;
                }
            }
            BindingPatternKind::AssignmentPattern(def) => {
                self.collect_bound_names(&def.left, out)?;
            }
        }
        Ok(())
    }

    fn lower_oxc_binding_pattern(
        &mut self,
        pattern: &BindingPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        match &pattern.kind {
            BindingPatternKind::BindingIdentifier(id) => {
                let span = self.oxc_span(id.span)?;
                if self.current_ir().strict
                    && matches!(id.name.as_str(), "eval" | "arguments")
                {
                    return Err(Error::syntax("invalid destructuring target", span));
                }
                let name = self.names.intern(id.name.as_str());
                if lexical {
                    self.register_lexical_binding(name, span, span, is_const, false)?;
                } else {
                    self.register_var_binding(name, span, span)?;
                }
                self.emit_identifier(
                    name,
                    span,
                    if lexical { IdentifierAccess::Initialize } else { IdentifierAccess::Put },
                )?;
                Ok(())
            }
            BindingPatternKind::ObjectPattern(obj) => {
                self.lower_oxc_object_binding_pattern(obj, lexical, is_const)
            }
            BindingPatternKind::ArrayPattern(arr) => {
                self.lower_oxc_array_binding_pattern(arr, lexical, is_const)
            }
            BindingPatternKind::AssignmentPattern(_) => {
                // Should not appear as a top-level binding pattern kind —
                // defaults are handled by the parent (array/object) helpers.
                self.oxc_unsupported(pattern.span(), "assignment pattern at binding position")
            }
        }
    }

    /// Object pattern: { a, b: c, ['d']: e, ...rest }
    ///
    /// Stack before:  ... src
    /// Stack after:   ...
    fn lower_oxc_object_binding_pattern(
        &mut self,
        obj: &ObjectPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        self.emit_instruction(Instruction::ToObject)?;
        let has_rest = obj.rest.is_some();

        // Collect static key strings for rest exclusion (computed keys are
        // evaluated per spec but cannot be excluded ahead of time; for the
        // rest element QuickJS accumulates *all* evaluated keys, including
        // computed ones, into the exclusion set at runtime.  We approximate
        // by tracking static keys and appending computed keys as they are
        // evaluated — see the computed branch below.)
        let mut excluded_key_constants: Vec<u32> = Vec::new();

        for property in &obj.properties {
            if property.computed {
                // { [expr]: pattern }
                // stack: ... src
                self.emit_instruction(Instruction::Dup)?;
                // stack: ... src src
                let key_expr = property.key.as_expression()
                    .ok_or_else(|| Error::internal("computed binding key is not an expression"))?;
                self.lower_oxc_expression(key_expr)?;
                // stack: ... src src key
                self.emit_instruction(Instruction::GetArrayEl)?;
                // stack: ... src value
                self.lower_oxc_object_property_value(&property.value, lexical, is_const)?;
                // stack: ... src
            } else {
                // static key: identifier / string / numeric literal
                let key_str: String = match &property.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
                    PropertyKey::StringLiteral(s) => s.value.as_str().to_owned(),
                    PropertyKey::NumericLiteral(n) => n.raw.as_deref().unwrap_or("0").to_owned(),
                    other => match other.as_expression() {
                        Some(Expression::StringLiteral(s)) => s.value.as_str().to_owned(),
                        Some(Expression::NumericLiteral(n)) => n.raw.as_deref().unwrap_or("0").to_owned(),
                        _ => return self.oxc_unsupported(property.span, "this object pattern key"),
                    },
                };
                // Strict code reserves `yield`/`await` as binding names:
                // the shorthand binding property is an early error.
                if property.shorthand
                    && matches!(&property.key, PropertyKey::StaticIdentifier(_))
                    && (key_str == "yield" || key_str == "await")
                    && self.current_ir().strict
                {
                    let span = self.oxc_span(property.span)?;
                    return Err(Error::syntax("unexpected token in expression", span));
                }
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(&key_str)?,
                )))?;
                if has_rest {
                    excluded_key_constants.push(key);
                }
                // stack: ... src
                self.emit_instruction(Instruction::Dup)?;
                self.emit_instruction(Instruction::GetField(key))?;
                self.lower_oxc_object_property_value(&property.value, lexical, is_const)?;
            }
        }

        if let Some(rest) = &obj.rest {
            // {a, b, ...rest}
            // CopyDataExcluded reads excluded property keys via own_property_keys(excluded_obj).
            // stack: ... src
            self.emit_instruction(Instruction::Object)?;
            for key in &excluded_key_constants {
                self.emit_instruction(Instruction::Undefined)?;
                self.emit_instruction(Instruction::DefineField(*key))?;
            }
            // stack: ... src excl
            self.emit_instruction(Instruction::Object)?;
            // stack: ... src excl target
            self.emit_instruction(Instruction::CopyDataPropertiesExcluded {
                target_depth: 0,
                source_depth: 2,
                excluded_depth: 1,
            })?;
            // stack unchanged: ... src excl target
            self.emit_instruction(Instruction::Nip)?; // ... src target
            self.emit_instruction(Instruction::Nip)?; // ... target
            self.lower_oxc_binding_pattern(&rest.argument, lexical, is_const)?;
        } else {
            // Drop the source object
            self.emit_instruction(Instruction::Drop)?;
        }
        Ok(())
    }

    /// Push a string constant's value onto the stack (helper for rest exclusion).
    fn emit_push_atom_constant(&mut self, key: u32) -> Result<(), Error> {
        self.emit_instruction(Instruction::PushConst(key))?;
        Ok(())
    }

    /// Handle a property value that may carry a default or be a nested pattern.
    /// Expects TOS = extracted value. Consumes it.
    fn lower_oxc_object_property_value(
        &mut self,
        value: &BindingPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        if let BindingPatternKind::AssignmentPattern(def) = &value.kind {
            // stack: ... extracted_value
            self.emit_instruction(Instruction::Dup)?;
            self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
            let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            self.emit_instruction(Instruction::Drop)?;
            self.lower_oxc_expression(&def.right)?;
            let end = self.current_ir().ops.len();
            self.patch_jump(skip, end)?;
            self.lower_oxc_binding_pattern(&def.left, lexical, is_const)?;
        } else {
            self.lower_oxc_binding_pattern(value, lexical, is_const)?;
        }
        Ok(())
    }
    /// Handle a property value that may carry a default or be a nested pattern.
    /// Expects TOS = extracted value. Consumes it.
    fn lower_oxc_object_property_default_and_nest(
        &mut self,
        value: &BindingPattern<'_>,
        lexical: bool,
        is_const: bool,
        _key: u32,
        _has_rest: bool,
    ) -> Result<(), Error> {
        // If the value is an AssignmentPattern it carries a default
        if let BindingPatternKind::AssignmentPattern(default_pattern) = &value.kind {
            // stack: ... extracted_value
            self.emit_instruction(Instruction::Dup)?;
            self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
            let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            self.emit_instruction(Instruction::Drop)?;
            self.lower_oxc_expression(&default_pattern.right)?;
            let end = self.current_ir().ops.len();
            self.patch_jump(skip, end)?;
            self.lower_oxc_binding_pattern(&default_pattern.left, lexical, is_const)?;
        } else {
            self.lower_oxc_binding_pattern(value, lexical, is_const)?;
        }
        Ok(())
    }

    /// Array pattern: [a, , b, ...rest]
    ///
    /// Uses ForOfStart/ForOfNext iterator protocol.
    ///
    /// ForOfNext semantics: pushes (value, done_flag).
    ///   done_flag = false → iterator valid, value is the element
    ///   done_flag = true  → iterator exhausted, value = undefined
    ///
    /// Stack before:  ... src
    /// Stack after:   ...
    fn lower_oxc_array_binding_pattern(
        &mut self,
        arr: &ArrayPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        // The destructured source value becomes the three-slot record.
        self.emit_instruction(Instruction::ForOfStart)?;
        self.push_destructuring_iterator_control()?;

        for element in &arr.elements {
            // record -> record, value, done. The done flag drops first; the
            // value stays (undefined when the iterator finished), so a
            // default applies uniformly to both hole and exhausted cases.
            self.emit_instruction(Instruction::ForOfNext(0))?;
            self.emit_instruction(Instruction::Drop)?;
            match element {
                None => {
                    self.emit_instruction(Instruction::Drop)?;
                }
                Some(elem) => {
                    if let BindingPatternKind::AssignmentPattern(def) = &elem.kind {
                        // A default applies only to the undefined value.
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
                        let use_default =
                            self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
                        let not_default = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        let use_default_target = self.current_ir().ops.len();
                        self.patch_jump(use_default, use_default_target)?;
                        self.emit_instruction(Instruction::Drop)?;
                        self.lower_oxc_expression(&def.right)?;
                        let bind_site = self.current_ir().ops.len();
                        self.patch_jump(not_default, bind_site)?;
                        self.lower_oxc_binding_pattern(&def.left, lexical, is_const)?;
                    } else {
                        self.lower_oxc_binding_pattern(elem, lexical, is_const)?;
                    }
                }
            }
        }

        if let Some(rest) = &arr.rest {
            self.emit_instruction(Instruction::ArrayFrom(0))?;
            self.emit_instruction(Instruction::PushI32(0))?;
            let loop_top = self.current_ir().ops.len();
            self.emit_instruction(Instruction::ForOfNext(2))?;
            let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // done == true: value is undefined.
            self.emit_instruction(Instruction::Drop)?;
            let exit_loop = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            let has_val_target = self.current_ir().ops.len();
            self.patch_jump(has_val, has_val_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 5;
            self.emit_instruction(Instruction::DefineArrayEl)?;
            self.emit_instruction(Instruction::Inc)?;
            self.emit_instruction(Instruction::Goto(loop_top as u32))?;
            let after_loop = self.current_ir().ops.len();
            self.patch_jump(exit_loop, after_loop)?;
            // record, rest array, index
            self.current_ir_mut().context.stack_depth = entry_depth + 4;
            self.emit_instruction(Instruction::Drop)?; // drop index
            // record + rest array: bind the rest pattern against the array so
            // the record stays the top stack region for the close below.
            self.current_ir_mut().context.stack_depth = entry_depth + 3;
            self.lower_oxc_binding_pattern(&rest.argument, lexical, is_const)?;
            // The exhausted record remains alone on TOS.
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        } else {
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        }
        // The pattern consumed the destructured source value.
        self.require_stack_depth(entry_depth.wrapping_sub(1), "array binding pattern")?;
        Ok(())
    }


    /// OXC parses iteratively, so an AST can nest far deeper than the
    /// recursive descent QuickJS (and the old parser) would ever produce.
    /// The lowering walk is recursive; charge the parser stack guard so
    /// pathological nesting reports QuickJS's stack-overflow diagnostic
    /// instead of exhausting the native stack.
    fn oxc_check_lowering_stack(&self, span: tachyon_frontend::oxc::span::Span) -> Result<(), Error> {
        if self.stack_guard.check_physical().is_err() {
            let span = self.oxc_span(span).unwrap_or_default();
            return Err(Error::syntax(
                "stack overflow".to_string(),
                span,
            ));
        }
        Ok(())
    }

    fn lower_oxc_expression(&mut self, expression: &Expression<'_>) -> Result<(), Error> {
        self.oxc_check_lowering_stack(expression.span())?;
        match expression {
            Expression::NumericLiteral(literal) => {
                if self.current_ir().strict
                    && oxc_number_is_legacy_octal(literal.raw.as_deref())
                {
                    return Err(Error::syntax(
                        "octal literals are deprecated in strict mode",
                        self.oxc_span(literal.span)?,
                    ));
                }
                self.emit_value_at(
                    Value::number(literal.value),
                    Some(self.oxc_offset(literal.span.start)?),
                )
            }
            Expression::StringLiteral(literal) => {
                if self.current_ir().strict
                    && oxc_string_has_legacy_octal_escape(literal.raw.as_deref())
                {
                    return Err(Error::syntax(
                        "octal escape sequences are not allowed in strict mode",
                        self.oxc_span(literal.span)?,
                    ));
                }
                let string = JsString::try_from_utf8(literal.value.as_str())?;
                self.emit_atom_string_at(string, self.oxc_offset(literal.span.start)?)
            }
            Expression::BooleanLiteral(literal) => self
                .emit_instruction_at(
                    if literal.value {
                        Instruction::PushTrue
                    } else {
                        Instruction::PushFalse
                    },
                    self.oxc_offset(literal.span.start)?,
                )
                .map(|_| ()),
            Expression::NullLiteral(literal) => self
                .emit_instruction_at(Instruction::Null, self.oxc_offset(literal.span.start)?)
                .map(|_| ()),
            Expression::BigIntLiteral(literal) => {
                let value = crate::engine::value::bigint::JsBigInt::parse_js_string(
                    literal.value.as_str(),
                )
                .map_err(|error| {
                    let span = self.oxc_span(literal.span())
                        .unwrap_or_default();
                    Error::syntax(
                        format!("invalid BigInt literal: {error}"),
                        span,
                    )
                })?;
                self.emit_value_at(
                    Value::BigInt(value),
                    Some(self.oxc_offset(literal.span.start)?),
                )
            }
            Expression::RegExpLiteral(literal) => {
                use std::rc::Rc;
                let pattern_text = literal.regex.pattern.text.as_str();
                let pattern = JsString::try_from_utf8(pattern_text)?;
                let mut flags_string = String::new();
                let flags = literal.regex.flags;
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::G) { flags_string.push('g'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::I) { flags_string.push('i'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::M) { flags_string.push('m'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::S) { flags_string.push('s'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::U) { flags_string.push('u'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::Y) { flags_string.push('y'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::D) { flags_string.push('d'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::V) { flags_string.push('v'); }
                let flags = JsString::try_from_utf8(&flags_string)?;
                let program = oxide_regexp::compile(
                    &pattern.utf16_units().collect::<Vec<_>>(),
                    &flags.utf16_units().collect::<Vec<_>>(),
                )
                .map_err(|error| {
                    let kind = match error.kind() {
                        oxide_regexp::CompileErrorKind::Internal => ErrorKind::JsInternal,
                        oxide_regexp::CompileErrorKind::Syntax
                        | oxide_regexp::CompileErrorKind::TooManyCaptures
                        | oxide_regexp::CompileErrorKind::TooManyRegisters => ErrorKind::Syntax,
                    };
                    let message = oxide_regexp::javascript_compile_error_message(&error).to_owned();
                    let span = self.oxc_span(literal.span())
                        .unwrap_or_default();
                    Error::new(kind, message).with_span(span)
                })?;
                let constant = self.add_constant(IrConstant::RegExp {
                    pattern,
                    program: Rc::new(program),
                })?;
                self.emit_instruction_at(
                    Instruction::RegExp(constant),
                    self.oxc_offset(literal.span.start)?,
                )
                .map(|_| ())
            }
            Expression::Identifier(identifier) => {
                if identifier.name.as_str() == "arguments" && self.current_ir().arguments_forbidden {
                    return Err(Error::syntax(
                        "'arguments' identifier is not allowed in class field initializer",
                        self.oxc_span(identifier.span)?,
                    ));
                }
                if identifier.name.as_str() == "await"
                    && self.current_ir().context.in_class_static_block
                {
                    return Err(Error::syntax(
                        "unexpected 'await' keyword",
                        self.oxc_span(identifier.span)?,
                    ));
                }
                if identifier.name.as_str() == "yield"
                    && (self.current_ir().strict
                        || matches!(
                            self.current_ir().execution_kind,
                            BytecodeFunctionKind::Generator | BytecodeFunctionKind::AsyncGenerator
                        ))
                {
                    return Err(Error::syntax(
                        "unexpected 'yield' keyword",
                        self.oxc_span(identifier.span)?,
                    ));
                }
                if self.current_ir().strict && oxc_is_strict_reserved_word(identifier.name.as_str()) {
                    return Err(Error::syntax(
                        format!("unexpected token in expression: '{}'", identifier.name.as_str()),
                        self.oxc_span(identifier.span)?,
                    ));
                }
                let name = self.names.intern(identifier.name.as_str());
                self.emit_identifier(name, self.oxc_span(identifier.span)?, IdentifierAccess::Get)?;
                Ok(())
            }
            Expression::ThisExpression(expression) => {
                if self.current_ir().kind == FunctionKind::Arrow
                    || self.current_ir().derived_class_constructor
                {
                    let span = self.oxc_span(expression.span)?;
                    let name = self.oxc_pseudo_name(
                        crate::engine::compiler::pseudo_binding::THIS_LOCAL_NAME,
                    );
                    self.emit_identifier(name, span, IdentifierAccess::Get)?;
                } else {
                    self.emit_instruction_at(
                        Instruction::PushThis,
                        self.oxc_offset(expression.span.start)?,
                    )?;
                }
                Ok(())
            }
            Expression::BinaryExpression(expression) => {
                self.lower_oxc_expression(&expression.left)?;
                self.lower_oxc_expression(&expression.right)?;
                let instruction = oxc_binary_instruction(expression.operator)
                    .ok_or_else(|| Error::internal("unknown OXC binary operator"))?;
                self.emit_instruction_at(instruction, self.oxc_offset(expression.span.start)?)?;
                Ok(())
            }
            Expression::LogicalExpression(expression) => {
                if expression.operator == LogicalOperator::Coalesce {
                    let mut operands = Vec::new();
                    let mut current: &Expression<'_> = &expression.left;
                    operands.push(&expression.right);
                    while let Expression::LogicalExpression(left_logical) = current {
                        if left_logical.operator == LogicalOperator::Coalesce {
                            operands.push(&left_logical.right);
                            current = &left_logical.left;
                        } else {
                            break;
                        }
                    }
                    operands.push(current);
                    operands.reverse();
                    let mut jumps = Vec::with_capacity(operands.len() - 1);
                    for (index, operand) in operands.iter().enumerate() {
                        self.lower_oxc_expression(operand)?;
                        if index + 1 < operands.len() {
                            self.emit_instruction(Instruction::Dup)?;
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            jumps.push(self.emit_instruction(Instruction::IfFalse(u32::MAX))?);
                            self.emit_instruction(Instruction::Drop)?;
                        }
                    }
                    let end = self.current_ir().ops.len();
                    for jump in jumps {
                        self.patch_jump(jump, end)?;
                    }
                    return Ok(());
                }
                self.lower_oxc_expression(&expression.left)?;
                self.emit_instruction(Instruction::Dup)?;
                let jump = self.emit_instruction(if expression.operator == LogicalOperator::And {
                    Instruction::IfFalse(u32::MAX)
                } else {
                    Instruction::IfTrue(u32::MAX)
                })?;
                self.emit_instruction(Instruction::Drop)?;
                self.lower_oxc_expression(&expression.right)?;
                let end = self.current_ir().ops.len();
                self.patch_jump(jump, end)
            }
            Expression::UnaryExpression(expression) => {
                if expression.operator == UnaryOperator::Delete {
                    // Delete semantics depend on the argument type without pre-evaluating it.
                    let mut target = &expression.argument;
                    while let Expression::ParenthesizedExpression(paren) = target {
                        target = &paren.expression;
                    }
                    match target {
                        Expression::PrivateFieldExpression(member) => {
                            return Err(Error::syntax(
                                "cannot delete a private class field",
                                self.oxc_span(member.field.span)?,
                            ));
                        }
                        Expression::ChainExpression(chain) => {
                            return self.lower_oxc_chain_expression(chain, true);
                        }
                        Expression::StaticMemberExpression(member) => {
                            if self.oxc_is_super_expression(&member.object) {
                                let span = self.oxc_span(member.span)?;
                                self.lower_oxc_super_base(span)?;
                                let key = JsString::try_from_utf8(
                                    member.property.name.as_str(),
                                )?;
                                self.emit_atom_string_at(
                                    key,
                                    self.oxc_offset(member.span.start)?,
                                )?;
                                self.emit_instruction(Instruction::ThrowDeleteSuper)?;
                                return Ok(());
                            }
                            self.lower_oxc_expression(&member.object)?;
                            let key = JsString::try_from_utf8(member.property.name.as_str())?;
                            self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                            self.emit_instruction(Instruction::Delete)?;
                            return Ok(());
                        }
                        Expression::ComputedMemberExpression(member) => {
                            if self.oxc_is_super_expression(&member.object) {
                                let span = self.oxc_span(member.span)?;
                                self.lower_oxc_super_base(span)?;
                                self.lower_oxc_expression(&member.expression)?;
                                self.emit_instruction(Instruction::ThrowDeleteSuper)?;
                                return Ok(());
                            }
                            self.lower_oxc_expression(&member.object)?;
                            self.lower_oxc_expression(&member.expression)?;
                            self.emit_instruction(Instruction::Delete)?;
                            return Ok(());
                        }
                        Expression::Identifier(identifier) => {
                            let span = self.oxc_span(identifier.span)?;
                            if self.current_ir().strict {
                                let end_span = self.oxc_span(tachyon_frontend::oxc::span::Span::new(
                                    expression.span.end,
                                    expression.span.end,
                                ))?;
                                return Err(Error::syntax(
                                    "cannot delete a direct reference in strict mode",
                                    end_span,
                                ));
                            }
                            let name = self.names.intern(identifier.name.as_str());
                            self.emit_identifier(name, span, IdentifierAccess::Delete)?;
                            return Ok(());
                        }
                        _ => {
                            // delete <non-reference> evaluates but always returns true
                            self.lower_oxc_expression(target)?;
                            self.emit_instruction(Instruction::Drop)?;
                            self.emit_instruction(Instruction::PushTrue)?;
                            return Ok(());
                        }
                    }
                }
                let typeof_identifier = expression.operator == UnaryOperator::Typeof;
                let start = self.current_ir().ops.len();
                self.lower_oxc_expression(&expression.argument)?;
                if typeof_identifier
                    && self.current_ir().ops.len() == start + 1
                    && let Some(operation) = self.current_ir_mut().ops.get_mut(start)
                    && let IrOp::Identifier { access, .. } = &mut operation.op
                {
                    *access = IdentifierAccess::GetOrUndefined;
                }
                let instruction = match expression.operator {
                    UnaryOperator::UnaryNegation => Instruction::Neg,
                    UnaryOperator::UnaryPlus => Instruction::Plus,
                    UnaryOperator::LogicalNot => Instruction::Not,
                    UnaryOperator::BitwiseNot => Instruction::BitNot,
                    UnaryOperator::Typeof => Instruction::TypeOf,
                    UnaryOperator::Void => Instruction::Drop,
                    UnaryOperator::Delete => unreachable!(),
                };
                self.emit_instruction_at(instruction, self.oxc_offset(expression.span.start)?)?;
                if expression.operator == UnaryOperator::Void {
                    self.emit_instruction(Instruction::Undefined)?;
                }
                Ok(())
            }
            Expression::ConditionalExpression(expression) => {
                self.lower_oxc_expression(&expression.test)?;
                let otherwise = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                self.lower_oxc_expression(&expression.consequent)?;
                let end = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                let alternate = self.current_ir().ops.len();
                self.patch_jump(otherwise, alternate)?;
                self.lower_oxc_expression(&expression.alternate)?;
                let target = self.current_ir().ops.len();
                self.patch_jump(end, target)
            }
            Expression::SequenceExpression(expression) => {
                for (index, item) in expression.expressions.iter().enumerate() {
                    self.lower_oxc_expression(item)?;
                    if index + 1 != expression.expressions.len() {
                        self.emit_instruction(Instruction::Drop)?;
                    }
                }
                Ok(())
            }
            Expression::ParenthesizedExpression(expression) => {
                self.lower_oxc_expression(&expression.expression)
            }
            Expression::AssignmentExpression(expression) => self.lower_oxc_assignment(expression),
            Expression::PrivateFieldExpression(expression) => {
                self.lower_oxc_expression(&expression.object)?;
                let name = self.names.intern(expression.field.name.as_str());
                let span = self.oxc_span(expression.field.span)?;
                let scope = self.current_ir().context.current_scope;
                let span_idx = self.current_ir_mut().operands.add_span(span)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::Get,
                })?;
                Ok(())
            }
            Expression::PrivateInExpression(expression) => {
                self.lower_oxc_expression(&expression.right)?;
                let name = self.names.intern(expression.left.name.as_str());
                let span = self.oxc_span(expression.left.span)?;
                let scope = self.current_ir().context.current_scope;
                let span_idx = self.current_ir_mut().operands.add_span(span)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::In,
                })?;
                Ok(())
            }
            Expression::StaticMemberExpression(expression) => {
                if self.oxc_is_super_expression(&expression.object) {
                    return self.lower_oxc_super_property_static(expression);
                }
                self.lower_oxc_expression(&expression.object)?;
                let key =
                    self.add_constant(crate::engine::compiler::model::ir::IrConstant::Primitive(
                        Value::String(JsString::try_from_utf8(expression.property.name.as_str())?),
                    ))?;
                let dot_pos = self
                    .lexer
                    .source()
                    .get(expression.object.span().end as usize..expression.property.span.start as usize)
                    .and_then(|s| s.find('.'))
                    .map(|i| expression.object.span().end + i as u32)
                    .unwrap_or(expression.span.start);
                self.emit_instruction_at(
                    Instruction::GetField(key),
                    self.oxc_offset(dot_pos)?,
                )?;
                Ok(())
            }
            Expression::ComputedMemberExpression(expression) => {
                if self.oxc_is_super_expression(&expression.object) {
                    return self.lower_oxc_super_property_computed(expression);
                }
                self.lower_oxc_expression(&expression.object)?;
                self.lower_oxc_expression(&expression.expression)?;
                self.emit_instruction_at(
                    Instruction::GetArrayEl,
                    self.oxc_offset(expression.span.start)?,
                )?;
                Ok(())
            }
            Expression::CallExpression(expression) => self.lower_oxc_call(expression),
            Expression::ChainExpression(chain) => self.lower_oxc_chain_expression(chain, false),
            Expression::FunctionExpression(function) => {
                let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
                self.emit(IrOp::MakeClosure(constant))?;
                Ok(())
            }
            Expression::ArrowFunctionExpression(function) => self.lower_oxc_arrow(function),
            Expression::ArrayExpression(array) => self.lower_oxc_array(array),
            Expression::ObjectExpression(object) => self.lower_oxc_object(object),
            Expression::ClassExpression(class) => self.lower_oxc_class(class, true),
            Expression::NewExpression(expression) => self.lower_oxc_new(expression),
            Expression::UpdateExpression(expression) => self.lower_oxc_update(expression),
            Expression::TemplateLiteral(template) => {
                self.lower_oxc_template_literal(template)
            }
            Expression::TaggedTemplateExpression(template) => {
                self.lower_oxc_tagged_template(template)
            }
            Expression::ImportExpression(import) => {
                self.lower_oxc_expression(&import.source)?;
                if let Some(options) = &import.options {
                    self.lower_oxc_expression(options)?;
                } else {
                    self.emit_instruction(Instruction::Undefined)?;
                }
                self.emit_instruction_at(
                    Instruction::Import,
                    self.oxc_offset(import.span.start)?,
                )?;
                Ok(())
            }
            Expression::AwaitExpression(expression) => {
                // QuickJS checks the execution kind at the await token:
                // a non-async function rejects the keyword outright, and
                // a parameter default reports the default-expression error
                // (both at the await token's own span).
                if !matches!(
                    self.current_ir().execution_kind,
                    BytecodeFunctionKind::Async | BytecodeFunctionKind::AsyncGenerator
                ) {
                    return Err(Error::syntax(
                        "unexpected 'await' keyword",
                        self.oxc_span(expression.span)?,
                    ));
                }
                if !self.current_ir().context.in_function_body {
                    return Err(Error::syntax(
                        "await in default expression",
                        self.oxc_span(expression.span)?,
                    ));
                }
                self.lower_oxc_expression(&expression.argument)?;
                self.emit_instruction(Instruction::Await)?;
                Ok(())
            }
            Expression::YieldExpression(expression) => self.lower_oxc_yield(expression),
            Expression::MetaProperty(meta) => self.lower_oxc_meta_property(meta),
            Expression::Super(expression) => {
                // A Super node outside member/call positions is a syntax
                // error; QuickJS reports it at the token following 'super'.
                Err(Error::syntax(
                    "invalid use of 'super'".to_string(),
                    self.oxc_span(expression.span)?,
                ))
            }
            _ => self.oxc_unsupported(expression.span(), "this expression"),
        }
    }

    fn lower_oxc_assignment(&mut self, expression: &AssignmentExpression<'_>) -> Result<(), Error> {
        if self.current_ir().strict {
            if let AssignmentTarget::AssignmentTargetIdentifier(identifier) = &expression.left {
                if matches!(identifier.name.as_str(), "eval" | "arguments") {
                    return Err(Error::syntax(
                        "invalid lvalue in strict mode",
                        self.oxc_span(identifier.span)?,
                    ));
                }
                if oxc_is_strict_reserved_word(identifier.name.as_str()) {
                    return Err(Error::syntax(
                        format!("unexpected token in expression: '{}'", identifier.name.as_str()),
                        self.oxc_span(identifier.span)?,
                    ));
                }
            }
        }
        // Simple assignment
        if expression.operator == AssignmentOperator::Assign {
            match &expression.left {
                AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                    use crate::engine::compiler::model::ir::IdentifierReferenceAccess;
                    let name = self.names.intern(identifier.name.as_str());
                    let span = self.oxc_span(identifier.span)?;
                    let scope = self.current_ir().context.current_scope;
                    let mut is_static_local_or_closure = false;
                    let mut has_dynamic_env = false;
                    let mut cur_fn = Some(self.current_function);
                    let mut cur_scope = Some(scope);
                    while let (Some(fn_idx), Some(sc)) = (cur_fn, cur_scope) {
                        if self.functions[fn_idx]
                            .ir
                            .ops
                            .iter()
                            .any(|op| matches!(op.op, IrOp::EvalCall { .. }))
                            || self.functions[fn_idx]
                                .ir
                                .scopes
                                .iter()
                                .any(|s| s.kind == ScopeKind::With)
                        {
                            has_dynamic_env = true;
                        }
                        if let Some(binding) = self.functions[fn_idx].ir.binding_from_scope(sc, name) {
                            if !matches!(binding.storage, BindingStorage::Global) {
                                is_static_local_or_closure = true;
                            }
                            break;
                        }
                        if let Some(parent) = self.functions[fn_idx].parent {
                            cur_fn = Some(parent.function);
                            cur_scope = Some(parent.definition_scope);
                        } else {
                            break;
                        }
                    }
                    if is_static_local_or_closure || !has_dynamic_env {
                        self.lower_oxc_expression(&expression.right)?;
                        if expression.span.start == identifier.span.start
                            && oxc_is_anonymous_function_definition(&expression.right)
                        {
                            let name_const = self.add_constant(IrConstant::Primitive(
                                Value::String(JsString::try_from_utf8(identifier.name.as_str())?),
                            ))?;
                            self.emit_instruction(Instruction::SetName(name_const))?;
                        }
                        self.emit_identifier(name, span, IdentifierAccess::Set)?;
                    } else {
                        self.emit_identifier_reference_inherited(
                            name,
                            span,
                            scope,
                            IdentifierReferenceAccess::Prepare,
                        )?;
                        self.lower_oxc_expression(&expression.right)?;
                        if expression.span.start == identifier.span.start
                            && oxc_is_anonymous_function_definition(&expression.right)
                        {
                            let name_const = self.add_constant(IrConstant::Primitive(
                                Value::String(JsString::try_from_utf8(identifier.name.as_str())?),
                            ))?;
                            self.emit_instruction(Instruction::SetName(name_const))?;
                        }
                        self.emit_identifier_reference_inherited(
                            name,
                            span,
                            scope,
                            IdentifierReferenceAccess::Set,
                        )?;
                    }
                    return Ok(());
                }
                AssignmentTarget::StaticMemberExpression(member) => {
                    if self.oxc_is_super_expression(&member.object) {
                        let span = self.oxc_span(member.span)?;
                        self.lower_oxc_super_base(span)?;
                        let key = JsString::try_from_utf8(member.property.name.as_str())?;
                        self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                        self.lower_oxc_expression(&expression.right)?;
                        self.emit_instruction(Instruction::Insert4)?;
                        self.emit_instruction(Instruction::PutSuperValue)?;
                        return Ok(());
                    }
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&expression.right)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(member.property.name.as_str())?
                    )))?;
                    self.emit_instruction(Instruction::Insert2)?;
                    self.emit_instruction(Instruction::PutField(key))?;
                    return Ok(());
                }
                AssignmentTarget::ComputedMemberExpression(member) => {
                    if self.oxc_is_super_expression(&member.object) {
                        let span = self.oxc_span(member.span)?;
                        self.lower_oxc_super_base(span)?;
                        self.lower_oxc_expression(&member.expression)?;
                        self.lower_oxc_expression(&expression.right)?;
                        self.emit_instruction(Instruction::Insert4)?;
                        self.emit_instruction(Instruction::PutSuperValue)?;
                        return Ok(());
                    }
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&member.expression)?;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Insert3)?;
                    self.emit_instruction(Instruction::PutArrayEl)?;
                    return Ok(());
                }
                AssignmentTarget::ArrayAssignmentTarget(array) => {
                    let entry_depth = self.current_ir().context.stack_depth;
                    let initializer_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let assignment_target = self.current_ir().ops.len();
                    // The backward edge carries the retained expression result
                    // below the value the pattern consumes.
                    self.current_ir_mut().context.stack_depth = entry_depth
                        .checked_add(2)
                        .ok_or_else(|| Error::new(ErrorKind::JsInternal, "stack overflow"))?;
                    self.lower_oxc_array_assignment_target(array)?;
                    self.require_stack_depth(entry_depth + 1, "assignment pattern")?;
                    let done_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let initializer_target = self.current_ir().ops.len();
                    self.patch_jump(initializer_jump, initializer_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Dup)?;
                    self.require_stack_depth(entry_depth + 2, "assignment pattern initializer")?;
                    self.emit_instruction(Instruction::Goto(
                        u32::try_from(assignment_target)
                            .map_err(|_| Error::new(ErrorKind::JsInternal, "out of memory"))?,
                    ))?;
                    let done_target = self.current_ir().ops.len();
                    self.patch_jump(done_jump, done_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 1;
                    return Ok(());
                }
                AssignmentTarget::PrivateFieldExpression(member) => {
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Insert2)?;
                    let name = self.names.intern(member.field.name.as_str());
                    let span = self.oxc_span(member.field.span)?;
                    let scope = self.current_ir().context.current_scope;
                    let span_idx = self.current_ir_mut().operands.add_span(span)?;
                    self.emit(IrOp::PrivateField {
                        name,
                        span: span_idx,
                        scope,
                        access: crate::engine::compiler::model::ir::PrivateFieldAccess::Put,
                    })?;
                    return Ok(());
                }
                AssignmentTarget::ObjectAssignmentTarget(object) => {
                    let entry_depth = self.current_ir().context.stack_depth;
                    let initializer_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let assignment_target = self.current_ir().ops.len();
                    self.current_ir_mut().context.stack_depth = entry_depth
                        .checked_add(2)
                        .ok_or_else(|| Error::new(ErrorKind::JsInternal, "stack overflow"))?;
                    self.lower_oxc_object_assignment_target(object)?;
                    self.require_stack_depth(entry_depth + 1, "assignment pattern")?;
                    let done_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let initializer_target = self.current_ir().ops.len();
                    self.patch_jump(initializer_jump, initializer_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Dup)?;
                    self.require_stack_depth(entry_depth + 2, "assignment pattern initializer")?;
                    self.emit_instruction(Instruction::Goto(
                        u32::try_from(assignment_target)
                            .map_err(|_| Error::new(ErrorKind::JsInternal, "out of memory"))?,
                    ))?;
                    let done_target = self.current_ir().ops.len();
                    self.patch_jump(done_jump, done_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 1;
                    return Ok(());
                }
                _ => return self.oxc_unsupported(expression.span(), "this assignment target"),
            }
        }

        // Logical assignments: &&=, ||=, ??=
        if matches!(expression.operator, AssignmentOperator::LogicalAnd | AssignmentOperator::LogicalOr | AssignmentOperator::LogicalNullish) {
            match &expression.left {
                AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                    let name = self.names.intern(identifier.name.as_str());
                    let span = self.oxc_span(identifier.span)?;
                    self.emit_identifier(name, span, IdentifierAccess::Get)?;
                    self.emit_instruction(Instruction::Dup)?;
                    let jump = match expression.operator {
                        AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                        AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                        AssignmentOperator::LogicalNullish => {
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                        }
                        _ => unreachable!(),
                    };
                    // condition branch: drop dup, eval rhs, Set leaves value on stack
                    self.emit_instruction(Instruction::Drop)?;
                    self.lower_oxc_expression(&expression.right)?;
                    if expression.span.start == identifier.span.start
                        && oxc_is_anonymous_function_definition(&expression.right)
                    {
                        let name_const = self.add_constant(IrConstant::Primitive(
                            Value::String(JsString::try_from_utf8(identifier.name.as_str())?),
                        ))?;
                        self.emit_instruction(Instruction::SetName(name_const))?;
                    }
                    self.emit_identifier(name, span, IdentifierAccess::Set)?;
                    let end_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let end = self.current_ir().ops.len();
                    self.patch_jump(jump, end)?;
                    self.patch_jump(end_jump, end)?;
                    return Ok(());
                }
                AssignmentTarget::StaticMemberExpression(member) => {
                    let entry_depth = self.current_ir().context.stack_depth;
                    if self.oxc_is_super_expression(&member.object) {
                        let span = self.oxc_span(member.span)?;
                        self.lower_oxc_super_base(span)?;
                        let key = JsString::try_from_utf8(member.property.name.as_str())?;
                        self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                        self.emit_instruction(Instruction::Dup3)?;
                        self.emit_instruction(Instruction::GetSuperValue)?;
                        self.emit_instruction(Instruction::Dup)?;
                        let short_circuit_jump = match expression.operator {
                            AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                            AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                            AssignmentOperator::LogicalNullish => {
                                self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                                self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                            }
                            _ => unreachable!(),
                        };
                        self.emit_instruction(Instruction::Drop)?;
                        self.lower_oxc_expression(&expression.right)?;
                        self.emit_instruction(Instruction::Insert4)?;
                        self.emit_instruction(Instruction::PutSuperValue)?;
                        let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        let nip_target = self.current_ir().ops.len();
                        self.patch_jump(short_circuit_jump, nip_target)?;
                        self.current_ir_mut().context.stack_depth = entry_depth + 4;
                        self.emit_instruction(Instruction::Nip)?;
                        self.emit_instruction(Instruction::Nip)?;
                        self.emit_instruction(Instruction::Nip)?;
                        let end = self.current_ir().ops.len();
                        self.patch_jump(end_goto, end)?;
                        return Ok(());
                    }
                    self.lower_oxc_expression(&member.object)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(member.property.name.as_str())?
                    )))?;
                    // GetField2 (1,2): obj → obj, old_val
                    self.emit_instruction(Instruction::GetField2(key))?;
                    // Dup (1,2): → obj, old_val, old_val(dup)
                    self.emit_instruction(Instruction::Dup)?;
                    // IfFalse/IfTrue (1,0): consumes dup → obj, old_val
                    let short_circuit_jump = match expression.operator {
                        AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                        AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                        AssignmentOperator::LogicalNullish => {
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                        }
                        _ => unreachable!(),
                    };
                    // After IfFalse: depth = entry+2 (obj, old_val)
                    // Assign path (fall-through):
                    self.emit_instruction(Instruction::Drop)?; // drop old_val → entry+1
                    self.lower_oxc_expression(&expression.right)?;  // → entry+2
                    self.emit_instruction(Instruction::Insert2)?;    // → entry+3
                    self.emit_instruction(Instruction::PutField(key))?; // → entry+1
                    let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    // Short-circuit path: depth was entry+2 at IfFalse, reset
                    let nip_target = self.current_ir().ops.len();
                    self.patch_jump(short_circuit_jump, nip_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 2;
                    // stack: obj, old_val
                    self.emit_instruction(Instruction::Nip)?; // remove obj → entry+1 (old_val)
                    let end = self.current_ir().ops.len();
                    self.patch_jump(end_goto, end)?;
                    return Ok(());
                }
                AssignmentTarget::ComputedMemberExpression(member) => {
                    // Logical computed member: a[k] &&= v etc.
                    let entry_depth = self.current_ir().context.stack_depth;
                    if self.oxc_is_super_expression(&member.object) {
                        let span = self.oxc_span(member.span)?;
                        self.lower_oxc_super_base(span)?;
                        self.lower_oxc_expression(&member.expression)?;
                        self.emit_instruction(Instruction::Dup3)?;
                        self.emit_instruction(Instruction::GetSuperValue)?;
                        self.emit_instruction(Instruction::Dup)?;
                        let short_circuit_jump = match expression.operator {
                            AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                            AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                            AssignmentOperator::LogicalNullish => {
                                self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                                self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                            }
                            _ => unreachable!(),
                        };
                        self.emit_instruction(Instruction::Drop)?;
                        self.lower_oxc_expression(&expression.right)?;
                        self.emit_instruction(Instruction::Insert4)?;
                        self.emit_instruction(Instruction::PutSuperValue)?;
                        let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        let nip_target = self.current_ir().ops.len();
                        self.patch_jump(short_circuit_jump, nip_target)?;
                        self.current_ir_mut().context.stack_depth = entry_depth + 4;
                        self.emit_instruction(Instruction::Nip)?;
                        self.emit_instruction(Instruction::Nip)?;
                        self.emit_instruction(Instruction::Nip)?;
                        let end = self.current_ir().ops.len();
                        self.patch_jump(end_goto, end)?;
                        return Ok(());
                    }
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&member.expression)?;
                    // GetArrayEl3 (2,3): obj key → obj key old_val
                    self.emit_instruction(Instruction::GetArrayEl3)?;
                    // Dup (1,2): → obj, key, old_val, old_val(dup)
                    self.emit_instruction(Instruction::Dup)?;
                    let short_circuit_jump = match expression.operator {
                        AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                        AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                        AssignmentOperator::LogicalNullish => {
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                        }
                        _ => unreachable!(),
                    };
                    // After branch: depth = entry+3 (obj, key, old_val)
                    // Assign path:
                    self.emit_instruction(Instruction::Drop)?; // → entry+2 (obj, key)
                    self.lower_oxc_expression(&expression.right)?;  // → entry+3
                    self.emit_instruction(Instruction::Insert3)?;    // → entry+4
                    self.emit_instruction(Instruction::PutArrayEl)?; // → entry+1 (rhs)
                    let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    // Short-circuit path: reset to entry+3
                    let nip_target = self.current_ir().ops.len();
                    self.patch_jump(short_circuit_jump, nip_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 3;
                    self.emit_instruction(Instruction::Nip)?; // remove key → entry+2 (obj, old_val)
                    self.emit_instruction(Instruction::Nip)?; // remove obj → entry+1 (old_val)
                    let end = self.current_ir().ops.len();
                    self.patch_jump(end_goto, end)?;
                    return Ok(());
                }
                AssignmentTarget::PrivateFieldExpression(member) => {
                    let entry_depth = self.current_ir().context.stack_depth;
                    self.lower_oxc_expression(&member.object)?;
                    let name = self.names.intern(member.field.name.as_str());
                    let span = self.oxc_span(member.field.span)?;
                    let scope = self.current_ir().context.current_scope;
                    let span_idx = self.current_ir_mut().operands.add_span(span)?;
                    self.emit(IrOp::PrivateField {
                        name,
                        span: span_idx,
                        scope,
                        access: crate::engine::compiler::model::ir::PrivateFieldAccess::GetKeepReceiver,
                    })?;
                    self.emit_instruction(Instruction::Dup)?;
                    let short_circuit_jump = match expression.operator {
                        AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                        AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                        AssignmentOperator::LogicalNullish => {
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                        }
                        _ => unreachable!(),
                    };
                    self.emit_instruction(Instruction::Drop)?;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Insert2)?;
                    self.emit(IrOp::PrivateField {
                        name,
                        span: span_idx,
                        scope,
                        access: crate::engine::compiler::model::ir::PrivateFieldAccess::Put,
                    })?;
                    let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let nip_target = self.current_ir().ops.len();
                    self.patch_jump(short_circuit_jump, nip_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 2;
                    self.emit_instruction(Instruction::Nip)?;
                    let end = self.current_ir().ops.len();
                    self.patch_jump(end_goto, end)?;
                    return Ok(());
                }
                _ => return self.oxc_unsupported(expression.span, "logical member assignment"),
            }
        }

        // Compound arithmetic/bitwise assignment
        let instruction = match expression.operator {
            AssignmentOperator::Addition => Instruction::Add,
            AssignmentOperator::Subtraction => Instruction::Sub,
            AssignmentOperator::Multiplication => Instruction::Mul,
            AssignmentOperator::Division => Instruction::Div,
            AssignmentOperator::Remainder => Instruction::Mod,
            AssignmentOperator::Exponential => Instruction::Pow,
            AssignmentOperator::ShiftLeft => Instruction::Shl,
            AssignmentOperator::ShiftRight => Instruction::Sar,
            AssignmentOperator::ShiftRightZeroFill => Instruction::Shr,
            AssignmentOperator::BitwiseOR => Instruction::BitOr,
            AssignmentOperator::BitwiseXOR => Instruction::BitXor,
            AssignmentOperator::BitwiseAnd => Instruction::BitAnd,
            _ => return self.oxc_unsupported(expression.span, "this compound assignment operator"),
        };
        match &expression.left {
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                let name = self.names.intern(identifier.name.as_str());
                let span = self.oxc_span(identifier.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Get)?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(instruction)?;
                self.emit_identifier(name, span, IdentifierAccess::Set)?;
                Ok(())
            }
            AssignmentTarget::StaticMemberExpression(member) => {
                if self.oxc_is_super_expression(&member.object) {
                    let span = self.oxc_span(member.span)?;
                    self.lower_oxc_super_base(span)?;
                    let key = JsString::try_from_utf8(member.property.name.as_str())?;
                    self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                    self.emit_instruction(Instruction::Dup3)?;
                    self.emit_instruction(Instruction::GetSuperValue)?;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(instruction)?;
                    self.emit_instruction(Instruction::Insert4)?;
                    self.emit_instruction(Instruction::PutSuperValue)?;
                    return Ok(());
                }
                self.lower_oxc_expression(&member.object)?;
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(member.property.name.as_str())?
                )))?;
                self.emit_instruction(Instruction::GetField2(key))?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(instruction)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::PutField(key))?;
                Ok(())
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                if self.oxc_is_super_expression(&member.object) {
                    let span = self.oxc_span(member.span)?;
                    self.lower_oxc_super_base(span)?;
                    self.lower_oxc_expression(&member.expression)?;
                    self.emit_instruction(Instruction::Dup3)?;
                    self.emit_instruction(Instruction::GetSuperValue)?;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(instruction)?;
                    self.emit_instruction(Instruction::Insert4)?;
                    self.emit_instruction(Instruction::PutSuperValue)?;
                    return Ok(());
                }
                self.lower_oxc_expression(&member.object)?;
                self.lower_oxc_expression(&member.expression)?;
                // GetArrayEl3: base key → base converted-key value  (net +1)
                self.emit_instruction(Instruction::GetArrayEl3)?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(instruction)?;
                self.emit_instruction(Instruction::Insert3)?;
                self.emit_instruction(Instruction::PutArrayEl)?;
                Ok(())
            }
            AssignmentTarget::PrivateFieldExpression(member) => {
                self.lower_oxc_expression(&member.object)?;
                let name = self.names.intern(member.field.name.as_str());
                let span = self.oxc_span(member.field.span)?;
                let scope = self.current_ir().context.current_scope;
                let span_idx = self.current_ir_mut().operands.add_span(span)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::GetKeepReceiver,
                })?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(instruction)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::Put,
                })?;
                Ok(())
            }
            _ => self.oxc_unsupported(expression.span(), "this assignment target"),
        }
    }
    /// Whether an expression is a Super node, looking through preserved
    /// parentheses on the way (OXC keeps ParenthesizedExpression nodes).
    fn oxc_is_super_expression(&mut self, mut expression: &Expression<'_>) -> bool {
        while let Expression::ParenthesizedExpression(paren) = expression {
            expression = &paren.expression;
        }
        matches!(expression, Expression::Super(_))
    }

    fn oxc_pseudo_name(&mut self, prefix: &'static str) -> NameId {
        self.names.intern(prefix)
    }

    /// Emit the `this` + HomeObject operand prefix and `GetSuper`, the
    /// reference QuickJS authenticates before a SuperProperty key runs.
    /// Both pseudo locals resolve in the owning method, or relay through an
    /// arrow's / direct eval's closure chain.
    fn lower_oxc_super_base(&mut self, span: Span) -> Result<(), Error> {
        if !self.current_ir().super_allowed {
            return Err(Error::syntax(
                "'super' is only valid in a method".to_string(),
                span,
            ));
        }
        let name = self.oxc_pseudo_name(crate::engine::compiler::pseudo_binding::THIS_LOCAL_NAME);
        self.emit_identifier(name, span, IdentifierAccess::Get)?;
        let name = self.oxc_pseudo_name(
            crate::engine::compiler::pseudo_binding::HOME_OBJECT_LOCAL_NAME,
        );
        self.emit_identifier(name, span, IdentifierAccess::Get)?;
        self.emit_instruction(Instruction::GetSuper)?;
        Ok(())
    }

    fn lower_oxc_super_property_static(
        &mut self,
        member: &StaticMemberExpression<'_>,
    ) -> Result<(), Error> {
        let span = self.oxc_span(member.span)?;
        self.lower_oxc_super_base(span)?;
        let key = JsString::try_from_utf8(member.property.name.as_str())?;
        self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
        self.emit_instruction_at(
            Instruction::GetSuperValue,
            self.oxc_offset(member.span.start)?,
        )?;
        Ok(())
    }

    fn lower_oxc_super_property_computed(
        &mut self,
        member: &ComputedMemberExpression<'_>,
    ) -> Result<(), Error> {
        let span = self.oxc_span(member.span)?;
        self.lower_oxc_super_base(span)?;
        self.lower_oxc_expression(&member.expression)?;
        self.emit_instruction_at(
            Instruction::GetSuperValue,
            self.oxc_offset(member.span.start)?,
        )?;
        Ok(())
    }

    /// QuickJS super() in a derived constructor: authenticate the active
    /// function, super prototype and new.target before the arguments, then
    /// run the instance-initializer fixup.
    fn lower_oxc_super_call(&mut self, expression: &CallExpression<'_>) -> Result<(), Error> {
        let span = self.oxc_span(expression.span)?;
        if !self.current_ir().super_call_allowed {
            return Err(Error::syntax(
                "super() is only valid in a derived class constructor".to_string(),
                span,
            ));
        }
        let name = self.oxc_pseudo_name(
            crate::engine::compiler::pseudo_binding::ACTIVE_FUNCTION_LOCAL_NAME,
        );
        self.emit_identifier(name, span, IdentifierAccess::Get)?;
        self.emit_instruction(Instruction::GetSuper)?;
        let name = self.oxc_pseudo_name(crate::engine::compiler::pseudo_binding::NEW_TARGET_LOCAL_NAME);
        self.emit_identifier(name, span, IdentifierAccess::Get)?;
        self.emit_instruction(Instruction::MarkSuperCall)?;
        if expression.arguments.iter().any(|a| a.as_expression().is_none()) {
            let prefix_count = expression
                .arguments
                .iter()
                .take_while(|a| a.as_expression().is_some())
                .count();
            for argument in expression.arguments.iter().take(prefix_count) {
                self.lower_oxc_expression(argument.as_expression().unwrap())?;
            }
            let prefix = u16::try_from(prefix_count)
                .map_err(|_| Error::internal("too many prefix args before spread"))?;
            self.emit_instruction(Instruction::ArrayFrom(prefix))?;
            self.emit_instruction(Instruction::PushI32(prefix as i32))?;
            for argument in expression.arguments.iter().skip(prefix_count) {
                if let Some(value) = argument.as_expression() {
                    self.lower_oxc_expression(value)?;
                    self.emit_instruction(Instruction::DefineArrayEl)?;
                    self.emit_instruction(Instruction::Inc)?;
                } else {
                    let Argument::SpreadElement(spread) = argument else {
                        unreachable!()
                    };
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction(Instruction::Append)?;
                }
            }
            self.emit_instruction(Instruction::Drop)?;
            self.emit_instruction_at(
                Instruction::ApplySuper,
                self.oxc_offset(expression.span.start)?,
            )?;
        } else {
            for argument in &expression.arguments {
                self.lower_oxc_expression(argument.as_expression().unwrap())?;
            }
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many call arguments"))?;
            self.emit_instruction_at(
                Instruction::ConstructSuper(count),
                self.oxc_offset(expression.span.start)?,
            )?;
        }
        self.emit_instruction(Instruction::Dup)?;
        let name = self.oxc_pseudo_name(crate::engine::compiler::pseudo_binding::THIS_LOCAL_NAME);
        self.emit_identifier(name, span, IdentifierAccess::InitializeDerivedThis)?;
        let name = self.oxc_pseudo_name(
            crate::engine::compiler::pseudo_binding::ACTIVE_FUNCTION_LOCAL_NAME,
        );
        self.emit_identifier(name, span, IdentifierAccess::Get)?;
        self.emit_instruction(Instruction::CallClassInstanceInitializer)?;
        Ok(())
    }

    fn lower_oxc_chain_expression(
        &mut self,
        chain: &ChainExpression<'_>,
        is_delete: bool,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        let mut short_circuit_jumps = Vec::new();
        let mut short_circuit_method_jumps = Vec::new();
        match &chain.expression {
            ChainElement::StaticMemberExpression(member) => {
                self.lower_oxc_chain_inner(&member.object, &mut short_circuit_jumps, &mut short_circuit_method_jumps)?;
                if member.optional {
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                    short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                }
                if is_delete {
                    let key = JsString::try_from_utf8(member.property.name.as_str())?;
                    self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                    self.emit_instruction(Instruction::Delete)?;
                } else {
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(member.property.name.as_str())?,
                    )))?;
                    self.emit_instruction_at(
                        Instruction::GetField(key),
                        self.oxc_offset(member.span.start)?,
                    )?;
                }
            }
            ChainElement::ComputedMemberExpression(member) => {
                self.lower_oxc_chain_inner(&member.object, &mut short_circuit_jumps, &mut short_circuit_method_jumps)?;
                if member.optional {
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                    short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                }
                self.lower_oxc_expression(&member.expression)?;
                if is_delete {
                    self.emit_instruction(Instruction::Delete)?;
                } else {
                    self.emit_instruction_at(
                        Instruction::GetArrayEl,
                        self.oxc_offset(member.span.start)?,
                    )?;
                }
            }
            ChainElement::PrivateFieldExpression(member) => {
                if is_delete {
                    return Err(Error::syntax(
                        "cannot delete a private class field",
                        self.oxc_span(member.field.span)?,
                    ));
                }
                self.lower_oxc_chain_inner(&member.object, &mut short_circuit_jumps, &mut short_circuit_method_jumps)?;
                if member.optional {
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                    short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                }
                let name = self.names.intern(member.field.name.as_str());
                let span = self.oxc_span(member.field.span)?;
                let scope = self.current_ir().context.current_scope;
                let span_idx = self.current_ir_mut().operands.add_span(span)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::Get,
                })?;
            }
            ChainElement::CallExpression(call) => {
                self.lower_oxc_chain_call(call, &mut short_circuit_jumps, &mut short_circuit_method_jumps)?;
                if is_delete {
                    self.emit_instruction(Instruction::Drop)?;
                    self.emit_instruction(Instruction::PushTrue)?;
                }
            }
            _ => return self.oxc_unsupported(chain.span, "this optional chain element"),
        }
        if !short_circuit_jumps.is_empty() || !short_circuit_method_jumps.is_empty() {
            let end_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            if !short_circuit_method_jumps.is_empty() {
                let method_sc = self.current_ir().ops.len();
                for jump in short_circuit_method_jumps {
                    self.patch_jump(jump, method_sc)?;
                }
                self.current_ir_mut().context.stack_depth = entry_depth + 2;
                self.emit_instruction(Instruction::Drop)?;
            }
            let sc_target = self.current_ir().ops.len();
            for jump in short_circuit_jumps {
                self.patch_jump(jump, sc_target)?;
            }
            self.current_ir_mut().context.stack_depth = entry_depth + 1;
            self.emit_instruction(Instruction::Drop)?;
            self.emit_instruction(if is_delete {
                Instruction::PushTrue
            } else {
                Instruction::Undefined
            })?;
            let end = self.current_ir().ops.len();
            self.patch_jump(end_jump, end)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 1;
        }
        Ok(())
    }

    fn lower_oxc_chain_inner(
        &mut self,
        expression: &Expression<'_>,
        short_circuit_jumps: &mut Vec<usize>,
        short_circuit_method_jumps: &mut Vec<usize>,
    ) -> Result<(), Error> {
        match expression {
            Expression::StaticMemberExpression(member) => {
                self.lower_oxc_chain_inner(&member.object, short_circuit_jumps, short_circuit_method_jumps)?;
                if member.optional {
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                    short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                }
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(member.property.name.as_str())?,
                )))?;
                self.emit_instruction_at(
                    Instruction::GetField(key),
                    self.oxc_offset(member.span.start)?,
                )?;
                Ok(())
            }
            Expression::ComputedMemberExpression(member) => {
                self.lower_oxc_chain_inner(&member.object, short_circuit_jumps, short_circuit_method_jumps)?;
                if member.optional {
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                    short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                }
                self.lower_oxc_expression(&member.expression)?;
                self.emit_instruction_at(
                    Instruction::GetArrayEl,
                    self.oxc_offset(member.span.start)?,
                )?;
                Ok(())
            }
            Expression::PrivateFieldExpression(member) => {
                self.lower_oxc_chain_inner(&member.object, short_circuit_jumps, short_circuit_method_jumps)?;
                if member.optional {
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                    short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                }
                let name = self.names.intern(member.field.name.as_str());
                let span = self.oxc_span(member.field.span)?;
                let scope = self.current_ir().context.current_scope;
                let span_idx = self.current_ir_mut().operands.add_span(span)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::Get,
                })?;
                Ok(())
            }
            Expression::CallExpression(call) => {
                self.lower_oxc_chain_call(call, short_circuit_jumps, short_circuit_method_jumps)
            }
            _ => self.lower_oxc_expression(expression),
        }
    }

    fn lower_oxc_chain_call(
        &mut self,
        expression: &CallExpression<'_>,
        short_circuit_jumps: &mut Vec<usize>,
        short_circuit_method_jumps: &mut Vec<usize>,
    ) -> Result<(), Error> {
        use crate::engine::code::bytecode::ApplyKind;
        let is_method = matches!(
            &expression.callee,
            Expression::StaticMemberExpression(_)
                | Expression::ComputedMemberExpression(_)
                | Expression::PrivateFieldExpression(_)
        );
        if is_method {
            match &expression.callee {
                Expression::StaticMemberExpression(member) => {
                    self.lower_oxc_chain_inner(&member.object, short_circuit_jumps, short_circuit_method_jumps)?;
                    if member.optional {
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                        short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                    }
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(member.property.name.as_str())?,
                    )))?;
                    self.emit_instruction_at(
                        Instruction::GetField2(key),
                        self.oxc_offset(member.span.start)?,
                    )?;
                }
                Expression::ComputedMemberExpression(member) => {
                    self.lower_oxc_chain_inner(&member.object, short_circuit_jumps, short_circuit_method_jumps)?;
                    if member.optional {
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                        short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                    }
                    self.lower_oxc_expression(&member.expression)?;
                    self.emit_instruction_at(
                        Instruction::GetArrayEl2,
                        self.oxc_offset(member.span.start)?,
                    )?;
                }
                Expression::PrivateFieldExpression(member) => {
                    self.lower_oxc_chain_inner(&member.object, short_circuit_jumps, short_circuit_method_jumps)?;
                    if member.optional {
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                        short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                    }
                    let name = self.names.intern(member.field.name.as_str());
                    let span = self.oxc_span(member.field.span)?;
                    let scope = self.current_ir().context.current_scope;
                    let span_idx = self.current_ir_mut().operands.add_span(span)?;
                    self.emit(IrOp::PrivateField {
                        name,
                        span: span_idx,
                        scope,
                        access: crate::engine::compiler::model::ir::PrivateFieldAccess::GetKeepReceiver,
                    })?;
                }
                _ => unreachable!(),
            }
            if expression.optional {
                self.emit_instruction(Instruction::Dup)?;
                self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                short_circuit_method_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
            }
        } else {
            self.lower_oxc_chain_inner(&expression.callee, short_circuit_jumps, short_circuit_method_jumps)?;
            if expression.optional {
                self.emit_instruction(Instruction::Dup)?;
                self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                short_circuit_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
            }
        }
        let has_spread = expression.arguments.iter().any(|a| a.as_expression().is_none());
        if has_spread {
            let prefix_count = expression
                .arguments
                .iter()
                .take_while(|a| a.as_expression().is_some())
                .count();
            for arg in expression.arguments.iter().take(prefix_count) {
                self.lower_oxc_expression(arg.as_expression().unwrap())?;
            }
            let prefix = u16::try_from(prefix_count)
                .map_err(|_| Error::internal("too many prefix args before spread"))?;
            self.emit_instruction(Instruction::ArrayFrom(prefix))?;
            self.emit_instruction(Instruction::PushI32(prefix as i32))?;
            for arg in expression.arguments.iter().skip(prefix_count) {
                if let Some(expr) = arg.as_expression() {
                    self.lower_oxc_expression(expr)?;
                    self.emit_instruction(Instruction::DefineArrayEl)?;
                    self.emit_instruction(Instruction::Inc)?;
                } else {
                    let Argument::SpreadElement(spread) = arg else { unreachable!() };
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction(Instruction::Append)?;
                }
            }
            self.emit_instruction(Instruction::Drop)?;
            if is_method {
                self.emit_instruction(Instruction::Perm3)?;
            } else {
                self.emit_instruction(Instruction::Undefined)?;
                self.emit_instruction(Instruction::Swap)?;
            }
            self.emit_instruction_at(
                Instruction::Apply(ApplyKind::Call),
                self.oxc_offset(expression.span.start)?,
            )?;
        } else {
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::syntax("Too many call arguments", self.oxc_span(expression.span).unwrap_or_default()))?;
            for arg in &expression.arguments {
                self.lower_oxc_expression(arg.as_expression().unwrap())?;
            }
            let inst = if is_method {
                Instruction::CallMethod(count)
            } else {
                Instruction::Call(count)
            };
            self.emit_instruction_at(inst, self.oxc_offset(expression.span.start)?)?;
        }
        Ok(())
    }

    fn lower_oxc_call(&mut self, expression: &CallExpression<'_>) -> Result<(), Error> {
        use crate::engine::code::bytecode::ApplyKind;

        if matches!(expression.callee, Expression::Super(_)) {
            return self.lower_oxc_super_call(expression);
        }
        let mut unwrapped_callee = &expression.callee;
        while let Expression::ParenthesizedExpression(paren) = unwrapped_callee {
            unwrapped_callee = &paren.expression;
        }
        let method = matches!(
            unwrapped_callee,
            Expression::StaticMemberExpression(_)
                | Expression::ComputedMemberExpression(_)
                | Expression::PrivateFieldExpression(_)
        );
        use crate::engine::compiler::MAX_CALL_ARGUMENTS;
        let first_spread = expression.arguments.iter().position(|a| a.as_expression().is_none());
        let has_spread = first_spread.is_some();
        let fixed_prefix_count = first_spread.unwrap_or(expression.arguments.len());
        if (!has_spread && expression.arguments.len() > MAX_CALL_ARGUMENTS)
            || (has_spread && fixed_prefix_count >= MAX_CALL_ARGUMENTS)
        {
            return Err(Error::syntax(
                "Too many call arguments",
                self.oxc_span(expression.span)?,
            ));
        }

        self.lower_oxc_expression(&expression.callee)?;
        // QuickJS selects OP_eval from the syntactic callee before binding
        // resolution: a bare eval identifier call (parentheses are not AST
        // nodes in OXC) is the direct-eval form, while sequences like
        // (0, eval), conditionals, assignments, member calls and eval?.()
        // stay ordinary. The identifier getter stays on the stack as the
        // callee. Deciding from the AST callee keeps a SequenceExpression
        // that ends in an eval identifier out of the direct-eval form.
        let direct_eval_scope = if method || expression.optional {
            None
        } else {
            // OXC preserves ParenthesizedExpression nodes, and the
            // identifier operand has not been emitted yet at this point, so
            // decide directness from the callee's syntax: exactly a bare
            // `eval` identifier reference, looking through parentheses.
            let mut callee = &expression.callee;
            let syntactic_eval = loop {
                match callee {
                    Expression::ParenthesizedExpression(paren) => callee = &paren.expression,
                    Expression::Identifier(identifier) => {
                        break identifier.name.as_str() == "eval"
                    }
                    _ => break false,
                }
            };
            if syntactic_eval {
                Some(self.current_ir().context.current_scope)
            } else {
                None
            }
        };
        if method {
            let last = self
                .current_ir()
                .ops
                .len()
                .checked_sub(1)
                .ok_or_else(|| Error::internal("member call emitted no operation"))?;
            match &mut self.current_ir_mut().ops[last].op {
                IrOp::Bytecode(Instruction::GetField(key)) => {
                    let key = *key;
                    self.current_ir_mut().ops[last].op =
                        IrOp::Bytecode(Instruction::GetField2(key));
                }
                IrOp::Bytecode(Instruction::GetArrayEl) => {
                    self.current_ir_mut().ops[last].op = IrOp::Bytecode(Instruction::GetArrayEl2);
                }
                IrOp::Bytecode(Instruction::GetSuperValue) => {
                    self.current_ir_mut().ops[last].op =
                        IrOp::Bytecode(Instruction::GetSuperValueForCall);
                }
                IrOp::PrivateField {
                    access: access @ crate::engine::compiler::model::ir::PrivateFieldAccess::Get,
                    ..
                } => {
                    *access = crate::engine::compiler::model::ir::PrivateFieldAccess::GetKeepReceiver;
                }
                _ => return Err(Error::internal("member call did not end in a member read")),
            }
            self.current_ir_mut().context.stack_depth += 1;
        }

        if has_spread {
            // Count fixed args before first spread for ArrayFrom prefix.
            let prefix_count = expression.arguments.iter()
                .take_while(|a| a.as_expression().is_some())
                .count();
            // Emit fixed prefix args first.
            for arg in expression.arguments.iter().take(prefix_count) {
                self.lower_oxc_expression(arg.as_expression().unwrap())?;
            }
            let prefix = u16::try_from(prefix_count)
                .map_err(|_| Error::internal("too many prefix args before spread"))?;
            self.emit_instruction(Instruction::ArrayFrom(prefix))?;
            self.emit_instruction(Instruction::PushI32(prefix as i32))?;
            // Emit remaining args (spread and non-spread).
            for arg in expression.arguments.iter().skip(prefix_count) {
                if let Some(expr) = arg.as_expression() {
                    // Normal arg.
                    self.lower_oxc_expression(expr)?;
                    self.emit_instruction(Instruction::DefineArrayEl)?;
                    self.emit_instruction(Instruction::Inc)?;
                } else {
                    // SpreadElement.
                    let Argument::SpreadElement(spread) = arg else { unreachable!() };
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction(Instruction::Append)?;
                }
            }
            self.emit_instruction(Instruction::Drop)?;
            // Apply protocol: stack is func [obj] array.
            if method {
                // obj func array -> func obj array
                self.emit_instruction(Instruction::Perm3)?;
            } else {
                // func array -> func undefined array
                self.emit_instruction(Instruction::Undefined)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::Drop)?;
            }
            if let Some(scope) = direct_eval_scope {
                self.emit_at(
                    IrOp::EvalCall {
                        arguments: CallArguments::Spread,
                        scope,
                        environment: None,
                    },
                    self.oxc_offset(expression.span.start)?,
                )?;
            } else {
                self.emit_instruction_at(
                    Instruction::Apply(ApplyKind::Call),
                    self.oxc_offset(expression.span.start)?,
                )?;
            }
        } else {
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many call arguments"))?;
            for argument in &expression.arguments {
                self.lower_oxc_expression(argument.as_expression().unwrap())?;
            }
            if let Some(scope) = direct_eval_scope {
                self.emit_at(
                    IrOp::EvalCall {
                        arguments: CallArguments::Fixed(count),
                        scope,
                        environment: None,
                    },
                    self.oxc_offset(expression.span.start)?,
                )?;
            } else {
                let paren_pos = self
                    .lexer
                    .source()
                    .get(expression.callee.span().end as usize..expression.span.end as usize)
                    .and_then(|s| s.find('('))
                    .map(|i| expression.callee.span().end + i as u32)
                    .unwrap_or(expression.span.start);
                self.emit_instruction_at(
                    if method {
                        Instruction::CallMethod(count)
                    } else {
                        Instruction::Call(count)
                    },
                    self.oxc_offset(paren_pos)?,
                )?;
            }
        }
        Ok(())
    }

    fn lower_oxc_yield(&mut self, expression: &YieldExpression<'_>) -> Result<(), Error> {
        // QuickJS checks the execution kind at the yield token: a
        // non-generator rejects the keyword outright, and a parameter
        // default reports the default-expression error (both at the
        // yield token's own span).
        if !matches!(
            self.current_ir().execution_kind,
            BytecodeFunctionKind::Generator | BytecodeFunctionKind::AsyncGenerator
        ) {
            let span = self.oxc_span(expression.span)?;
            return Err(Error::syntax("unexpected 'yield' keyword", span));
        }
        if !self.current_ir().context.in_function_body {
            let span = self.oxc_span(expression.span)?;
            return Err(Error::syntax("yield in default expression", span));
        }
        if let Some(argument) = &expression.argument {
            self.lower_oxc_expression(argument)?;
        } else {
            self.emit_instruction(Instruction::Undefined)?;
        }
        self.anonymous_function_definition = None;
        let span = self.oxc_span(expression.span)?;
        let offset = self.oxc_offset(expression.span.start)?;
        if expression.delegate {
            let asynchronous = self.current_ir().execution_kind == BytecodeFunctionKind::AsyncGenerator;
            self.lower_oxc_yield_star(span, offset, asynchronous)?;
        } else {
            // AsyncGenerator awaits every ordinary yield operand before
            // publishing the iterator result.
            if self.current_ir().execution_kind == BytecodeFunctionKind::AsyncGenerator {
                self.emit_instruction_at(Instruction::Await, offset)?;
            }
            self.emit_instruction_at(Instruction::Yield, offset)?;
            let next = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            let depth = self.current_ir().context.stack_depth;
            self.emit_return_completion(span, true)?;
            let target = self.current_ir().ops.len();
            self.patch_jump(next, target)?;
            self.current_ir_mut().context.stack_depth = depth;
        }
        self.current_ir_mut().context.last_member_reference = None;
        self.current_ir_mut().context.last_identifier_reference = None;
        Ok(())
    }

    /// QuickJS's shared `yield*` delegation loop, ported from the legacy
    /// parser. Retains `iterator, next, placeholder, value/result`; the loop
    /// calls the delegate's cached `next`, suspends with each result, and
    /// handles `.return`/`.throw` resumptions through IteratorCall.
    fn lower_oxc_yield_star(
        &mut self,
        yield_span: Span,
        yield_offset: SourceOffset,
        asynchronous: bool,
    ) -> Result<(), Error> {
        let base_depth = self
            .current_ir()
            .context
            .stack_depth
            .checked_sub(1)
            .ok_or_else(|| Error::internal("yield* has no delegate operand"))?;
        let done = self.add_constant(IrConstant::Primitive(Value::String(
            JsString::from_static("done"),
        )))?;
        let value = self.add_constant(IrConstant::Primitive(Value::String(
            JsString::from_static("value"),
        )))?;

        self.emit_instruction(if asynchronous {
            Instruction::AsyncIteratorStart
        } else {
            Instruction::IteratorStart
        })?;
        // Second undefined is the initial argument for the delegate's cached
        // `next` method.
        self.emit_instruction(Instruction::Undefined)?;
        let loop_target = self.current_ir().ops.len();
        self.emit_instruction(Instruction::IteratorNext)?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCheckObject)?;
        self.emit_instruction(Instruction::GetField2(done))?;
        let initial_done = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;

        let yield_target = self.current_ir().ops.len();
        if asynchronous {
            self.emit_instruction(Instruction::GetField(value))?;
            self.emit_instruction_at(Instruction::AsyncYieldStar, yield_offset)?;
        } else {
            self.emit_instruction_at(Instruction::YieldStar, yield_offset)?;
        }
        self.emit_instruction(Instruction::Dup)?;
        let return_resume = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        self.emit_instruction(Instruction::Drop)?;
        let next_loop = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        self.patch_jump(next_loop, loop_target)?;

        // `.return(value)` and `.throw(value)` resume with a non-zero
        // discriminator: 1 for return, 2 for throw.
        self.current_ir_mut().context.stack_depth = base_depth + 5;
        let return_target = self.current_ir().ops.len();
        self.patch_jump(return_resume, return_target)?;
        self.emit_instruction(Instruction::PushI32(2))?;
        self.emit_instruction(Instruction::StrictEq)?;
        let throw_resume = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;

        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCall(IteratorCallKind::ReturnWithValue))?;
        let missing_return = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCheckObject)?;
        self.emit_instruction(Instruction::GetField2(done))?;
        let return_not_done = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(return_not_done, yield_target)?;
        self.emit_instruction(Instruction::GetField(value))?;
        let return_value = self.current_ir().ops.len();
        self.patch_jump(missing_return, return_value)?;
        for _ in 0..3 {
            self.emit_instruction(Instruction::Nip)?;
        }
        self.emit_return_completion(yield_span, true)?;

        self.current_ir_mut().context.stack_depth = base_depth + 4;
        let throw_target = self.current_ir().ops.len();
        self.patch_jump(throw_resume, throw_target)?;
        self.emit_instruction(Instruction::IteratorCall(IteratorCallKind::ThrowWithValue))?;
        let missing_throw = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCheckObject)?;
        self.emit_instruction(Instruction::GetField2(done))?;
        let throw_not_done = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(throw_not_done, yield_target)?;
        let throw_done = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        let missing_throw_target = self.current_ir().ops.len();
        self.patch_jump(missing_throw, missing_throw_target)?;
        self.emit_instruction(Instruction::IteratorCall(
            IteratorCallKind::ReturnWithoutValue,
        ))?;
        let close_missing = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        let iterator_throw = self.current_ir().ops.len();
        self.patch_jump(close_missing, iterator_throw)?;
        self.emit_instruction(Instruction::ThrowIteratorMissingThrow)?;

        let end_target = self.current_ir().ops.len();
        self.patch_jump(initial_done, end_target)?;
        self.patch_jump(throw_done, end_target)?;
        self.current_ir_mut().context.stack_depth = base_depth + 4;
        self.emit_instruction(Instruction::GetField(value))?;
        for _ in 0..3 {
            self.emit_instruction(Instruction::Nip)?;
        }
        Ok(())
    }

    fn lower_oxc_update(&mut self, expression: &UpdateExpression<'_>) -> Result<(), Error> {
        let is_inc = expression.operator == UpdateOperator::Increment;
        let op = match (expression.prefix, is_inc) {
            (true, true) => Instruction::Inc,
            (true, false) => Instruction::Dec,
            (false, true) => Instruction::PostInc,
            (false, false) => Instruction::PostDec,
        };
        match &expression.argument {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                if self.current_ir().strict
                    && matches!(identifier.name.as_str(), "eval" | "arguments")
                {
                    return Err(Error::syntax(
                        "invalid lvalue in strict mode",
                        self.oxc_span(identifier.span)?,
                    ));
                }
                let name = self.names.intern(identifier.name.as_str());
                let span = self.oxc_span(identifier.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Get)?;
                self.emit_instruction(op)?;
                if expression.prefix {
                    self.emit_identifier(name, span, IdentifierAccess::Set)?;
                } else {
                    self.emit_identifier(name, span, IdentifierAccess::Put)?;
                }
                Ok(())
            }
            SimpleAssignmentTarget::StaticMemberExpression(member) => {
                if self.oxc_is_super_expression(&member.object) {
                    let span = self.oxc_span(member.span)?;
                    self.lower_oxc_super_base(span)?;
                    let key = JsString::try_from_utf8(member.property.name.as_str())?;
                    self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                    self.emit_instruction(Instruction::Dup3)?;
                    self.emit_instruction(Instruction::GetSuperValue)?;
                    self.emit_instruction(op)?;
                    if expression.prefix {
                        self.emit_instruction(Instruction::Insert4)?;
                    } else {
                        self.emit_instruction(Instruction::Perm5)?;
                    }
                    self.emit_instruction(Instruction::PutSuperValue)?;
                    return Ok(());
                }
                self.lower_oxc_expression(&member.object)?;
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(member.property.name.as_str())?,
                )))?;
                self.emit_instruction(Instruction::GetField2(key))?;
                self.emit_instruction(op)?;
                if expression.prefix {
                    self.emit_instruction(Instruction::Insert2)?;
                } else {
                    self.emit_instruction(Instruction::Perm3)?;
                }
                self.emit_instruction(Instruction::PutField(key))?;
                Ok(())
            }
            SimpleAssignmentTarget::ComputedMemberExpression(member) => {
                if self.oxc_is_super_expression(&member.object) {
                    let span = self.oxc_span(member.span)?;
                    self.lower_oxc_super_base(span)?;
                    self.lower_oxc_expression(&member.expression)?;
                    self.emit_instruction(Instruction::Dup3)?;
                    self.emit_instruction(Instruction::GetSuperValue)?;
                    self.emit_instruction(op)?;
                    if expression.prefix {
                        self.emit_instruction(Instruction::Insert4)?;
                    } else {
                        self.emit_instruction(Instruction::Perm5)?;
                    }
                    self.emit_instruction(Instruction::PutSuperValue)?;
                    return Ok(());
                }
                self.lower_oxc_expression(&member.object)?;
                self.lower_oxc_expression(&member.expression)?;
                self.emit_instruction(Instruction::GetArrayEl3)?;
                self.emit_instruction(op)?;
                if expression.prefix {
                    self.emit_instruction(Instruction::Insert3)?;
                } else {
                    self.emit_instruction(Instruction::Perm4)?;
                }
                self.emit_instruction(Instruction::PutArrayEl)?;
                Ok(())
            }
            SimpleAssignmentTarget::PrivateFieldExpression(member) => {
                self.lower_oxc_expression(&member.object)?;
                let name = self.names.intern(member.field.name.as_str());
                let span = self.oxc_span(member.field.span)?;
                let scope = self.current_ir().context.current_scope;
                let span_idx = self.current_ir_mut().operands.add_span(span)?;
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::GetKeepReceiver,
                })?;
                self.emit_instruction(op)?;
                if expression.prefix {
                    self.emit_instruction(Instruction::Insert2)?;
                } else {
                    self.emit_instruction(Instruction::Perm3)?;
                }
                self.emit(IrOp::PrivateField {
                    name,
                    span: span_idx,
                    scope,
                    access: crate::engine::compiler::model::ir::PrivateFieldAccess::Put,
                })?;
                Ok(())
            }
            _ => self.oxc_unsupported(expression.span, "this update expression"),
        }
    }

    fn lower_oxc_array(&mut self, array: &ArrayExpression<'_>) -> Result<(), Error> {
        const MAX_DENSE_ARRAY_FROM: usize = 32;
        let offset = self.oxc_offset(array.span.start)?;
        let prefix_count = array
            .elements
            .iter()
            .take(MAX_DENSE_ARRAY_FROM)
            .take_while(|e| e.as_expression().is_some())
            .count();
        for element in array.elements.iter().take(prefix_count) {
            self.lower_oxc_expression(element.as_expression().unwrap())?;
        }
        self.emit_instruction_at(Instruction::ArrayFrom(prefix_count as u16), offset)?;
        if prefix_count == array.elements.len() {
            return Ok(());
        }

        let mut index = prefix_count;
        let mut dynamic_index = false;
        let mut needs_length = false;

        for element in array.elements.iter().skip(prefix_count) {
            match element {
                ArrayExpressionElement::SpreadElement(spread) => {
                    if !dynamic_index {
                        self.emit_instruction(Instruction::PushI32(index as i32))?;
                        dynamic_index = true;
                    }
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction(Instruction::Append)?;
                    needs_length = false;
                }
                ArrayExpressionElement::Elision(_) => {
                    if dynamic_index {
                        self.emit_instruction(Instruction::Inc)?;
                        needs_length = true;
                    } else {
                        index += 1;
                        needs_length = true;
                    }
                }
                _ => {
                    let expr = element.as_expression().unwrap();
                    if dynamic_index {
                        self.lower_oxc_expression(expr)?;
                        self.emit_instruction(Instruction::DefineArrayEl)?;
                        self.emit_instruction(Instruction::Inc)?;
                    } else {
                        self.lower_oxc_expression(expr)?;
                        let key = self.add_constant(IrConstant::Primitive(Value::String(
                            JsString::try_from_utf8(&index.to_string())?,
                        )))?;
                        self.emit_instruction(Instruction::DefineField(key))?;
                        index += 1;
                    }
                    needs_length = false;
                }
            }
        }

        if dynamic_index {
            if needs_length {
                let len_key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::from_static("length"),
                )))?;
                self.emit_instruction(Instruction::Dup1)?;
                self.emit_instruction(Instruction::Swap)?;
                self.emit_instruction(Instruction::PutField(len_key))?;
            } else {
                self.emit_instruction(Instruction::Drop)?;
            }
        } else if needs_length {
            let len_key = self.add_constant(IrConstant::Primitive(Value::String(
                JsString::from_static("length"),
            )))?;
            self.emit_instruction(Instruction::Dup)?;
            self.emit_instruction(Instruction::PushI32(index as i32))?;
            self.emit_instruction(Instruction::PutField(len_key))?;
        }
        Ok(())
    }


    fn lower_oxc_object(&mut self, object: &ObjectExpression<'_>) -> Result<(), Error> {
        self.emit_instruction_at(Instruction::Object, self.oxc_offset(object.span.start)?)?;
        let mut seen_proto = false;
        for property in &object.properties {
            match property {
                ObjectPropertyKind::SpreadProperty(spread) => {
                    // Object spread: target source -> target
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction_at(
                        Instruction::CopyDataProperties,
                        self.oxc_offset(spread.span.start)?,
                    )?;
                }
                ObjectPropertyKind::ObjectProperty(property) => {
                    use crate::engine::code::bytecode::DefineMethodKind;

                    if property.computed {
                        // QuickJS evaluates and canonicalizes the key before
                        // the value; the typed stack retains the canonical
                        // key until the define consumes it.
                        self.lower_oxc_expression(property.key.as_expression().unwrap())?;
                        self.emit_instruction(Instruction::ToPropKey)?;
                    }
                    match property.kind {
                        PropertyKind::Get | PropertyKind::Set => {
                            let method_kind = match property.kind {
                                PropertyKind::Get => DefineMethodKind::Getter,
                                PropertyKind::Set => DefineMethodKind::Setter,
                                _ => unreachable!(),
                            };
                            let function = match &property.value {
                                Expression::FunctionExpression(function) => function,
                                _ => {
                                    return Err(Error::internal(
                                        "object method value is not a function expression",
                                    ));
                                }
                            };
                            let valid_arity = match method_kind {
                                DefineMethodKind::Getter => {
                                    function.params.items.is_empty() && function.params.rest.is_none()
                                }
                                DefineMethodKind::Setter => {
                                    function.params.items.len() == 1 && function.params.rest.is_none()
                                }
                                _ => unreachable!(),
                            };
                            if !valid_arity {
                                return Err(Error::syntax(
                                    "invalid number of arguments for getter or setter",
                                    self.oxc_span(property.span)?,
                                ));
                            }
                            if function.r#async {
                                let keyword = self
                                    .find_async_keyword(property.span)?
                                    .ok_or_else(|| {
                                        Error::internal("async object method lost its keyword")
                                    })?;
                                self.pending_oxc_async_container = Some(keyword);
                            }
                            let constant =
                                self.lower_oxc_function(function, FunctionKind::Method)?;
                            self.emit(IrOp::MakeClosure(constant))?;
                            if property.computed {
                                self.emit_instruction(Instruction::DefineMethodComputed {
                                    kind: method_kind,
                                    enumerable: true,
                                })?;
                            } else {
                                let text = self.object_literal_key_text(property)?;
                                let key = self.add_constant(IrConstant::Primitive(
                                    Value::String(JsString::try_from_utf8(&text)?),
                                ))?;
                                self.emit_instruction(Instruction::DefineMethod {
                                    key,
                                    kind: method_kind,
                                    enumerable: true,
                                })?;
                            }
                        }
                        PropertyKind::Init => {
                            if property.method {
                                let function = match &property.value {
                                    Expression::FunctionExpression(function) => function,
                                    _ => {
                                        return Err(Error::internal(
                                            "object method value is not a function expression",
                                        ));
                                    }
                                };
                                if function.r#async {
                                    let keyword = self
                                        .find_async_keyword(property.span)?
                                        .ok_or_else(|| {
                                            Error::internal(
                                                "async object method lost its keyword",
                                            )
                                        })?;
                                    self.pending_oxc_async_container = Some(keyword);
                                }
                                let constant =
                                    self.lower_oxc_function(function, FunctionKind::Method)?;
                                self.emit(IrOp::MakeClosure(constant))?;
                                if property.computed {
                                    self.emit_instruction(Instruction::DefineMethodComputed {
                                        kind: DefineMethodKind::Method,
                                        enumerable: true,
                                    })?;
                                } else {
                                    let text = self.object_literal_key_text(property)?;
                                    let key = self.add_constant(IrConstant::Primitive(
                                        Value::String(JsString::try_from_utf8(&text)?),
                                    ))?;
                                    self.emit_instruction(Instruction::DefineMethod {
                                        key,
                                        kind: DefineMethodKind::Method,
                                        enumerable: true,
                                    })?;
                                }
                            } else {
                                self.lower_oxc_expression(&property.value)?;
                                if property.computed {
                                    if oxc_is_anonymous_function_definition(&property.value) {
                                        self.emit_instruction(Instruction::SetNameComputed)?;
                                    }
                                    self.emit_instruction(Instruction::DefineArrayEl)?;
                                    self.emit_instruction(Instruction::Drop)?;
                                } else {
                                    let text = self.object_literal_key_text(property)?;
                                    if text == "__proto__" && !property.shorthand {
                                        if seen_proto {
                                            return Err(Error::syntax(
                                                "duplicate __proto__ property name",
                                                self.oxc_span(property.span)?,
                                            ));
                                        }
                                        seen_proto = true;
                                        self.emit_instruction(Instruction::SetProto)?;
                                    } else {
                                        let key = self.add_constant(IrConstant::Primitive(
                                            Value::String(JsString::try_from_utf8(&text)?),
                                        ))?;
                                        if !property.shorthand
                                            && oxc_is_anonymous_function_definition(&property.value)
                                        {
                                            self.emit_instruction(Instruction::SetName(key))?;
                                        }
                                        self.emit_instruction(Instruction::DefineField(key))?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The text of a non-computed object literal key.
    fn object_literal_key_text(&mut self, property: &ObjectProperty<'_>) -> Result<String, Error> {
        Ok(match &property.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
            PropertyKey::StringLiteral(s) => s.value.as_str().to_owned(),
            PropertyKey::NumericLiteral(n) => {
                n.raw.as_deref().unwrap_or("0").to_owned()
            }
            _ => {
                return Err(Error::internal(
                    "computed object property reached the static-key path",
                ));
            }
        })
    }

    // ---- class declarations and expressions ----

    /// Lower one class definition. Mirrors the QuickJS frontend's op stream:
    /// outer lexical binding, class scope with an inner const name binding,
    /// heritage or Undefined, private-name scope, a placeholder constructor
    /// closure plus DefineClass, element publication on (ctor, proto),
    /// then instance/static initializer installation and binding
    /// initialization in the pinned order.
    fn lower_oxc_class(&mut self, class: &Class<'_>, expression: bool) -> Result<(), Error> {
        let class_name = match &class.id {
            Some(identifier) => JsString::try_from_utf8(identifier.name.as_str())?,
            None => JsString::from_static(""),
        };
        self.lower_oxc_class_named(class, expression, class_name)
    }

    /// Class lowering with an explicit runtime display name. `export default
    /// class` names anonymous classes `"default"` while authored names stay
    /// class-local bindings.
    fn lower_oxc_class_named(
        &mut self,
        class: &Class<'_>,
        expression: bool,
        class_name: JsString,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;

        let outer_strict = self.current_ir().strict;
        // The entire class definition is strict, including heritage and
        // computed keys; the surrounding mode returns before the outer
        // binding initializes.
        self.current_ir_mut().strict = true;

        let name: Option<(NameId, Span)> = match &class.id {
            Some(identifier) => {
                if identifier.name.as_str() == "await"
                    && self.current_ir().context.in_class_static_block
                {
                    return Err(Error::syntax(
                        "unexpected 'await' keyword",
                        self.oxc_span(identifier.span)?,
                    ));
                }
                Some((
                    self.names.intern(identifier.name.as_str()),
                    self.oxc_span(identifier.span)?,
                ))
            }
            None => None,
        };
        if !expression && name.is_none() {
            return Err(Error::syntax(
                "class statement requires a name",
                self.oxc_span(class.span)?,
            ));
        }
        let outer_binding = if expression { None } else { name };
        if let Some((outer_name, outer_span)) = outer_binding {
            self.register_lexical_binding(outer_name, outer_span, outer_span, false, false)?;
        }

        let class_scope = self.push_scope(ScopeKind::Block);
        if let Some((inner_name, inner_span)) = name {
            // The scope already covers the heritage expression, so a
            // same-name extends clause observes this inner TDZ.
            self.register_lexical_binding(inner_name, inner_span, inner_span, true, false)?;
        }

        let has_heritage = if let Some(super_class) = &class.super_class {
            self.lower_oxc_expression(super_class)?;
            true
        } else {
            self.emit_instruction(Instruction::Undefined)?;
            false
        };

        let private_scope = self.push_scope(ScopeKind::ClassPrivate);
        let constructor_placeholder = self.emit(IrOp::MakeClosure(u32::MAX))?;
        let class_name_constant =
            self.add_constant(IrConstant::Primitive(Value::String(class_name)))?;
        self.emit_instruction(Instruction::DefineClass {
            name: class_name_constant,
            has_heritage,
        })?;

        let mut constructor: Option<(u32, usize)> = None;
        let mut elements = OxcClassElementState::default();
        // OXC splits an async method whose key is separated from `async`
        // by a comment carrying a line terminator (or a raw U+2028/U+2029)
        // into a field named `async` plus the method. QuickJS's lookahead
        // skips comments, so it keeps one async method. Re-merge the pair
        // when no authored line terminator separates them.
        let mut element_index = 0;
        while element_index < class.body.body.len() {
            let element = &class.body.body[element_index];
            if let ClassElement::PropertyDefinition(field) = element {
                if self.oxc_async_field_precedes_method(class, element_index, field) {
                    let ClassElement::MethodDefinition(method) =
                        &class.body.body[element_index + 1]
                    else {
                        return Err(Error::internal(
                            "async field merge lost its method",
                        ));
                    };
                    self.lower_oxc_class_method_with_async_prefix(
                        method,
                        field,
                        &mut constructor,
                        &mut elements,
                        has_heritage,
                    )?;
                    element_index += 2;
                    continue;
                }
            }
            match element {
                ClassElement::MethodDefinition(method) => {
                    self.lower_oxc_class_method(method, &mut constructor, &mut elements, has_heritage)?;
                }
                ClassElement::StaticBlock(block) => {
                    self.lower_oxc_class_static_block(block, &mut elements)?;
                }
                ClassElement::PropertyDefinition(field) => {
                    self.lower_oxc_class_field(field, &mut elements)?;
                }
                other => {
                    return self.oxc_unsupported(
                        other.span(),
                        "private class accessors",
                    );
                }
            }
            element_index += 1;
        }

        let (constructor_constant, constructor_child) = match constructor {
            Some(parsed) => parsed,
            None if has_heritage => self.synthesize_oxc_derived_class_constructor(
                self.oxc_span(class.span)?,
            )?,
            None => self.synthesize_oxc_base_class_constructor(self.oxc_span(class.span)?)?,
        };
        let constructor_name = name.map_or_else(|| self.names.intern(""), |(name, _)| name);
        {
            let ctor = self
                .functions
                .get_mut(constructor_child)
                .ok_or_else(|| Error::internal("class constructor child disappeared"))?;
            ctor.class_constructor = true;
            ctor.derived_class_constructor = has_heritage;
            ctor.function_name = Some(constructor_name);
        }

        let placeholder = self
            .current_ir_mut()
            .ops
            .get_mut(constructor_placeholder)
            .ok_or_else(|| Error::internal("class constructor placeholder disappeared"))?;
        let IrOp::MakeClosure(index) = &mut placeholder.op else {
            return Err(Error::internal(
                "class constructor placeholder changed instruction kind",
            ));
        };
        *index = constructor_constant;

        self.finish_oxc_class_instance_initializer(&mut elements)?;

        // QuickJS keeps (ctor, proto) throughout element publication, then
        // drops the prototype and initializes the private class-name binding,
        // so computed keys observed its TDZ.
        self.emit_instruction(Instruction::Drop)?;
        if let Some((inner_name, inner_span)) = name {
            self.emit_instruction(Instruction::Dup)?;
            self.emit_identifier(inner_name, inner_span, IdentifierAccess::Initialize)?;
        }
        self.finish_oxc_class_static_initializer(&mut elements)?;
        self.pop_scope(private_scope)?;
        self.pop_scope(class_scope)?;

        self.current_ir_mut().strict = outer_strict;
        if expression {
            // The constructor remains as the expression value.
        } else {
            let (outer_name, outer_span) = outer_binding
                .ok_or_else(|| Error::internal("class declaration lost its outer binding"))?;
            self.emit_identifier(outer_name, outer_span, IdentifierAccess::Initialize)?;
        }
        Ok(())
    }

    /// Whether a PropertyDefinition is the `async` half of an async
    /// method OXC split apart: unescaped `async` key, no initializer,
    /// not computed, immediately followed by a MethodDefinition, and
    /// no authored line terminator between the two (comments skipped,
    /// so a U+2028 inside a block comment does not split the pair).
    fn oxc_async_field_precedes_method(
        &self,
        class: &Class<'_>,
        index: usize,
        field: &PropertyDefinition<'_>,
    ) -> bool {
        if field.computed
            || field.r#static
            || field.value.is_some()
            || index + 1 >= class.body.body.len()
        {
            return false;
        }
        let PropertyKey::StaticIdentifier(identifier) = &field.key else {
            return false;
        };
        if identifier.name.as_str() != "async" {
            return false;
        }
        let escaped = self
            .lexer
            .source()
            .get(field.key.span().start as usize..)
            .is_some_and(|text| text.starts_with('\\'));
        if escaped {
            return false;
        }
        if !matches!(
            class.body.body[index + 1],
            ClassElement::MethodDefinition(_),
        ) {
            return false;
        }
        let method = &class.body.body[index + 1];
        let gap = &self.lexer.source()[field.span.end as usize..method.span().start as usize];
        // An authored line terminator outside comments splits the pair;
        // QuickJS's simple lookahead skips comments entirely.
        let mut rest = gap;
        loop {
            if let Some(comment) = rest.find("/*") {
                let before = &rest[..comment];
                if before.contains('\n') || before.contains('\r') {
                    return false;
                }
                let Some(close) = rest[comment + 2..].find("*/") else {
                    return false;
                };
                rest = &rest[comment + 2 + close + 2..];
            } else {
                break;
            }
        }
        !(rest.contains('\n') || rest.contains('\r'))
    }

    /// Lower the merged async method: the field carries the async
    /// keyword's span; the method carries the grammar. Publication
    /// mirrors lower_oxc_class_method with the async execution kind.
    fn lower_oxc_class_method_with_async_prefix(
        &mut self,
        method: &MethodDefinition<'_>,
        field: &PropertyDefinition<'_>,
        constructor: &mut Option<(u32, usize)>,
        elements: &mut OxcClassElementState,
        has_heritage: bool,
    ) -> Result<(), Error> {
        use crate::engine::code::bytecode::DefineMethodKind;

        let is_static = method.r#static;
        if is_static {
            self.emit_instruction(Instruction::Swap)?;
        }
        let computed = method.computed;
        if let PropertyKey::PrivateIdentifier(private) = &method.key {
            if private.name == "constructor" {
                return Err(Error::syntax(
                    "invalid method name",
                    self.oxc_span(private.span)?,
                ));
            }
            if method.kind != MethodDefinitionKind::Method {
                return self.oxc_unsupported(method.span(), "private class accessors");
            }
            let name = self.names.intern(private.name.as_str());
            let span = self.oxc_span(private.span)?;
            let child = self.functions.len();
            let keyword = self
                .find_async_keyword(field.span)?
                .ok_or_else(|| Error::internal("async field lost its keyword"))?;
            self.pending_oxc_async_container = Some(keyword);
            let constant = self.lower_oxc_class_function(
                &method.value,
                OxcClassFunctionRole::PrivateClassMethod,
                method.span(),
            )?;
            self.functions[child].needs_home_object = true;
            self.emit(IrOp::MakeClosure(constant))?;
            let local = self.register_oxc_private_binding(name, span, is_static)?;
            let initializer = self.ensure_oxc_class_initializer(elements, is_static, span)?;
            self.functions[initializer].class_private_brand = true;
            self.emit_instruction(Instruction::InitializePrivateMethod(local))?;
        } else {
            if computed {
                let key = method
                    .key
                    .as_expression()
                    .ok_or_else(|| Error::internal("computed class key is not an expression"))?;
                self.lower_oxc_expression(key)?;
                self.emit_instruction(Instruction::ToPropKey)?;
            }
            let fixed = if computed {
                None
            } else {
                Some(match &method.key {
                    PropertyKey::StaticIdentifier(identifier) => {
                        identifier.name.as_str().to_owned()
                    }
                    PropertyKey::StringLiteral(literal) => literal.value.as_str().to_owned(),
                    PropertyKey::NumericLiteral(literal) => {
                        literal.raw.as_deref().unwrap_or("0").to_owned()
                    }
                    _ => {
                        return Err(Error::internal(
                            "computed class method reached the fixed-key path",
                        ));
                    }
                })
            };
            let is_constructor_name = fixed.as_deref() == Some("constructor");
            if !is_static && is_constructor_name {
                return Err(Error::syntax(
                    "invalid method name",
                    self.oxc_span(method.span())?,
                ));
            }
            if is_static && fixed.as_deref() == Some("prototype") {
                return Err(Error::syntax(
                    "invalid method name",
                    self.oxc_span(method.span())?,
                ));
            }
            let method_kind = match method.kind {
                MethodDefinitionKind::Get => DefineMethodKind::Getter,
                MethodDefinitionKind::Set => DefineMethodKind::Setter,
                _ => DefineMethodKind::Method,
            };
            let keyword = self
                .find_async_keyword(field.span)?
                .ok_or_else(|| Error::internal("async field lost its keyword"))?;
            self.pending_oxc_async_container = Some(keyword);
            let constant = self.lower_oxc_class_function(
                &method.value,
                OxcClassFunctionRole::ClassMethod,
                method.span(),
            )?;
            self.emit(IrOp::MakeClosure(constant))?;
            if computed {
                self.emit_instruction(Instruction::DefineMethodComputed {
                    kind: method_kind,
                    enumerable: false,
                })?;
            } else {
                let key_text = fixed
                    .ok_or_else(|| Error::internal("fixed class key lost its text"))?;
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(&key_text)?,
                )))?;
                self.emit_instruction(Instruction::DefineMethod {
                    key,
                    kind: method_kind,
                    enumerable: false,
                })?;
            }
        }
        if is_static {
            self.emit_instruction(Instruction::Swap)?;
        }
        Ok(())
    }
    /// Lower one MethodDefinition element. Static elements wrap publication
    /// in Swap so DefineMethod/InitializePrivateMethod always see (proto,
    /// closure) for instance members and (ctor, closure) for static ones.
    fn lower_oxc_class_method(
        &mut self,
        method: &MethodDefinition<'_>,
        constructor: &mut Option<(u32, usize)>,
        elements: &mut OxcClassElementState,
        has_heritage: bool,
    ) -> Result<(), Error> {
        use crate::engine::code::bytecode::DefineMethodKind;

        let is_static = method.r#static;
        if is_static {
            self.emit_instruction(Instruction::Swap)?;
        }
        let computed = method.computed;

        if let PropertyKey::PrivateIdentifier(private) = &method.key {
            if private.name == "constructor" {
                return Err(Error::syntax(
                    "invalid method name",
                    self.oxc_span(private.span)?,
                ));
            }
            let name = self.names.intern(private.name.as_str());
            let span = self.oxc_span(private.span)?;
            let child = self.functions.len();
            let constant = self.lower_oxc_class_function(
                &method.value,
                OxcClassFunctionRole::PrivateClassMethod,
                method.span(),
            )?;
            // A private method needs HomeObject even when its body never
            // mentions super: the runtime derives its unforgeable brand from
            // the callable's HomeObject.
            self.functions[child].needs_home_object = true;
            self.emit(IrOp::MakeClosure(constant))?;
            let (binding_kind, is_accessor) = match method.kind {
                MethodDefinitionKind::Get => (BindingKind::PrivateGetter { is_static }, true),
                MethodDefinitionKind::Set => (BindingKind::PrivateSetter { is_static }, true),
                _ => (BindingKind::PrivateMethod { is_static }, false),
            };
            let local = self.register_oxc_private_binding_with_kind(name, span, binding_kind)?;
            let initializer = self.ensure_oxc_class_initializer(elements, is_static, span)?;
            self.functions[initializer].class_private_brand = true;
            // The class stack holds the HomeObject immediately below the
            // closure; initialization consumes the closure and stores the
            // callable into the class-private local cell.
            if is_accessor {
                self.emit_instruction(Instruction::InitializePrivateAccessor(local))?;
            } else {
                self.emit_instruction(Instruction::InitializePrivateMethod(local))?;
            }
        } else {
            // Computed keys evaluate after the static Swap and before the
            // method closure exists, on the (object, key) operand pair.
            if computed {
                let key = method
                    .key
                    .as_expression()
                    .ok_or_else(|| Error::internal("computed class key is not an expression"))?;
                self.lower_oxc_expression(key)?;
                self.emit_instruction(Instruction::ToPropKey)?;
            }
            let fixed = if computed {
                None
            } else {
                Some(match &method.key {
                    PropertyKey::StaticIdentifier(identifier) => {
                        identifier.name.as_str().to_owned()
                    }
                    PropertyKey::StringLiteral(literal) => literal.value.as_str().to_owned(),
                    PropertyKey::NumericLiteral(literal) => {
                        literal.raw.as_deref().unwrap_or("0").to_owned()
                    }
                    _ => {
                        return Err(Error::internal(
                            "computed class method reached the fixed-key path",
                        ));
                    }
                })
            };
            let is_constructor_name = fixed.as_deref() == Some("constructor");
            if !is_static && is_constructor_name {
                if !matches!(
                    method.kind,
                    MethodDefinitionKind::Method | MethodDefinitionKind::Constructor
                ) || method.value.generator
                    || method.value.r#async
                {
                    return Err(Error::syntax(
                        "invalid method name",
                        self.oxc_span(method.span())?,
                    ));
                }
                if constructor.is_some() {
                    return Err(Error::syntax(
                        "property constructor appears more than once",
                        self.oxc_span(method.span())?,
                    ));
                }
                let child = self.functions.len();
                let constant = if has_heritage {
                    self.lower_oxc_class_function(
                        &method.value,
                        OxcClassFunctionRole::DerivedConstructor,
                        method.span(),
                    )?
                } else {
                    self.lower_oxc_class_function(
                        &method.value,
                        OxcClassFunctionRole::BaseConstructor,
                        method.span(),
                    )?
                };
                *constructor = Some((constant, child));
            } else {
                if is_static && fixed.as_deref() == Some("prototype") {
                    return Err(Error::syntax(
                        "invalid method name",
                        self.oxc_span(method.span())?,
                    ));
                }
                let method_kind = match method.kind {
                    MethodDefinitionKind::Get => DefineMethodKind::Getter,
                    MethodDefinitionKind::Set => DefineMethodKind::Setter,
                    _ => DefineMethodKind::Method,
                };
                let constant = self.lower_oxc_class_function(
                    &method.value,
                    OxcClassFunctionRole::ClassMethod,
                    method.span(),
                )?;
                self.emit(IrOp::MakeClosure(constant))?;
                if computed {
                    self.emit_instruction(Instruction::DefineMethodComputed {
                        kind: method_kind,
                        enumerable: false,
                    })?;
                } else {
                    let key_text = fixed
                        .ok_or_else(|| Error::internal("fixed class key lost its text"))?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(&key_text)?,
                    )))?;
                    self.emit_instruction(Instruction::DefineMethod {
                        key,
                        kind: method_kind,
                        enumerable: false,
                    })?;
                }
            }
        }
        if is_static {
            self.emit_instruction(Instruction::Swap)?;
        }
        Ok(())
    }

    /// Queue a class-member role for the next lower_oxc_function call.
    fn lower_oxc_class_function(
        &mut self,
        function: &Function<'_>,
        role: OxcClassFunctionRole,
        member_span: tachyon_frontend::oxc::span::Span,
    ) -> Result<u32, Error> {
        self.pending_oxc_class_role = Some(role);
        // An async value also queues its keyword span: the member span
        // starts at the static modifier and the inner Function span at
        // the open paren, so only the source scan can point the source
        // info at the async keyword.
        if function.r#async {
            let keyword = self
                .find_async_keyword(member_span)?
                .ok_or_else(|| Error::internal("async class method lost its keyword"))?;
            self.pending_oxc_async_container = Some(keyword);
        }
        self.lower_oxc_function(function, FunctionKind::Method)
    }

    /// QuickJS's default base constructor: guard against non-new calls, run
    /// the instance initializer on this, return undefined.
    fn synthesize_oxc_base_class_constructor(
        &mut self,
        class_span: Span,
    ) -> Result<(u32, usize), Error> {
        let parent = self.current_function;
        let child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope,
            }),
            FunctionKind::Method,
            FunctionSourceInfo {
                span: class_span,
                definition: SourceOffset::try_from_usize(class_span.start.byte_offset)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name: None,
                private_name_binding: false,
                class_constructor: true,
                derived_class_constructor: false,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict: true,
                super_capabilities: SuperCapabilities::PROPERTY,
            },
            &mut self.names,
        )?);
        self.current_function = child;
        self.emit_instruction(Instruction::CheckCtor)?;
        self.emit_instruction(Instruction::PushThis)?;
        self.emit_instruction(Instruction::PushActiveFunction)?;
        self.emit_instruction(Instruction::CallClassInstanceInitializer)?;
        self.emit_instruction(Instruction::Drop)?;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::Return)?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        Ok((constant, child))
    }

    /// QuickJS's default derived constructor forwards the frame's raw
    /// argc/argv through InitDerivedConstructor without materializing a rest
    /// Array, then runs the instance initializer on the initialized this.
    fn synthesize_oxc_derived_class_constructor(
        &mut self,
        class_span: Span,
    ) -> Result<(u32, usize), Error> {
        let parent = self.current_function;
        let child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope,
            }),
            FunctionKind::Method,
            FunctionSourceInfo {
                span: class_span,
                definition: SourceOffset::try_from_usize(class_span.start.byte_offset)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name: None,
                private_name_binding: false,
                class_constructor: true,
                derived_class_constructor: true,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict: true,
                super_capabilities: SuperCapabilities::CALL_AND_PROPERTY,
            },
            &mut self.names,
        )?);
        self.functions[child].allocate_derived_constructor_pseudo_bindings(&mut self.names)?;
        self.current_function = child;
        let this = self
            .current_ir()
            .this_local
            .ok_or_else(|| Error::internal("derived constructor has no this binding"))?;
        self.emit_instruction(Instruction::CheckCtor)?;
        self.emit_instruction(Instruction::InitDerivedConstructor)?;
        self.emit_instruction(Instruction::Dup)?;
        self.emit_instruction(Instruction::InitializeDerivedLocal(this))?;
        let active = self
            .current_ir()
            .active_function_local
            .ok_or_else(|| Error::internal("derived constructor has no active function"))?;
        self.emit_instruction(Instruction::GetLocal(active))?;
        self.emit_instruction(Instruction::CallClassInstanceInitializer)?;
        self.emit_instruction(Instruction::ReturnDerived(this))?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        Ok((constant, child))
    }

    /// Aggregate-initializer closure creation, mirroring the old frontend's
    /// ensure_class_initializer: a Method child named per flavor, strict,
    /// arguments_forbidden, HomeObject always installed.
    fn ensure_oxc_class_initializer(
        &mut self,
        elements: &mut OxcClassElementState,
        is_static: bool,
        span: Span,
    ) -> Result<usize, Error> {
        use crate::engine::code::function::metadata::ClassInitializerKind;

        let existing = if is_static {
            elements.static_initializer
        } else {
            elements.instance_initializer
        };
        if let Some(existing) = existing {
            return Ok(existing);
        }

        let parent = self.current_function;
        let child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        let initializer_name = if is_static {
            self.names.intern("<class_static_init>")
        } else {
            self.names.intern("<class_fields_init>")
        };
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope,
            }),
            FunctionKind::Method,
            FunctionSourceInfo {
                span,
                definition: SourceOffset::try_from_usize(span.start.byte_offset)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name: Some(initializer_name),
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
            &mut self.names,
        )?);
        self.functions[child].class_initializer_kind = Some(if is_static {
            ClassInitializerKind::StaticElements
        } else {
            ClassInitializerKind::InstanceFields
        });
        self.functions[child].arguments_forbidden = true;
        // QuickJS installs HomeObject on both aggregate initializer closures
        // even when only a nested arrow reads super.
        self.functions[child].needs_home_object = true;
        if is_static {
            elements.static_initializer = Some(child);
        } else {
            elements.instance_initializer = Some(child);
        }
        Ok(child)
    }

    /// One class static block: its statements lower into the shared static
    /// initializer child, executed at class definition time with `this` bound
    /// to the constructor. finish_oxc_class_static_initializer closes the child
    /// and emits the MakeClosure/RunClassStaticInitializer pair.
    fn lower_oxc_class_static_block(
        &mut self,
        block: &StaticBlock<'_>,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let span = self.oxc_span(block.span)?;
        let static_init = self.ensure_oxc_class_initializer(elements, true, span)?;
        let parent = self.current_function;
        self.current_function = static_init;
        let block_child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: static_init,
                definition_scope,
            }),
            FunctionKind::Method,
            FunctionSourceInfo {
                span,
                definition: SourceOffset::try_from_usize(span.start.byte_offset)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name: None,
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
            &mut self.names,
        )?);
        self.functions[block_child].class_initializer_kind =
            Some(crate::engine::code::function::metadata::ClassInitializerKind::StaticElements);
        self.functions[block_child].arguments_forbidden = true;
        self.functions[block_child].needs_home_object = true;
        self.current_function = block_child;
        self.current_ir_mut().context.in_function_body = true;
        self.current_ir_mut().context.in_class_static_block = true;
        let result = self.lower_oxc_statements(&block.body, StatementCompletion::Discard);
        if let Err(err) = result {
            self.current_function = parent;
            return Err(err);
        }
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::Return)?;
        self.functions[block_child].finish_parsing()?;
        self.current_function = static_init;
        let constant = self.add_constant(IrConstant::Child(block_child))?;
        self.emit(IrOp::MakeClosure(constant))?;
        self.emit_instruction(Instruction::CallClassStaticBlock)?;
        self.current_function = parent;
        Ok(())
    }

    /// One public class field, mirroring the old frontend's
    /// parse_public_class_field: the initializer lowers into the shared
    /// instance/static initializer child as PushThis, the computed key read
    /// back through a hidden const binding, the initializer value,
    /// DefineField/DefineFieldComputed, Drop. Computed keys evaluate in the
    /// class scope before any initializer runs.
    fn lower_oxc_class_field(
        &mut self,
        field: &PropertyDefinition<'_>,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let is_static = field.r#static;
        let span = self.oxc_span(field.span)?;

        if let PropertyKey::PrivateIdentifier(private) = &field.key {
            if private.name.as_str() == "constructor" {
                return Err(Error::syntax(
                    "invalid method name",
                    self.oxc_span(private.span)?,
                ));
            }
            let name = self.names.intern(private.name.as_str());
            let private_span = self.oxc_span(private.span)?;
            let local = self.register_oxc_private_binding_with_kind(
                name,
                private_span,
                crate::engine::compiler::model::bindings::BindingKind::PrivateField { is_static },
            )?;
            self.emit_instruction(Instruction::InitializePrivateName(local))?;
            let child = self.ensure_oxc_class_initializer(elements, is_static, span)?;
            let parent = self.current_function;
            self.current_function = child;
            self.current_ir_mut().context.in_function_body = true;
            self.emit_instruction(Instruction::PushThis)?;
            if let Some(value) = &field.value {
                self.lower_oxc_expression(value)?;
            } else {
                self.emit_instruction(Instruction::Undefined)?;
            }
            let scope = self.current_ir().context.current_scope;
            let span_idx = self.current_ir_mut().operands.add_span(private_span)?;
            self.emit(IrOp::PrivateField {
                name,
                span: span_idx,
                scope,
                access: crate::engine::compiler::model::ir::PrivateFieldAccess::Define,
            })?;
            self.emit_instruction(Instruction::Drop)?;
            self.current_function = parent;
            return Ok(());
        }

        let fixed = if field.computed {
            None
        } else {
            Some(match &field.key {
                PropertyKey::StaticIdentifier(identifier) => {
                    identifier.name.as_str().to_owned()
                }
                PropertyKey::StringLiteral(literal) => literal.value.as_str().to_owned(),
                PropertyKey::NumericLiteral(literal) => {
                    literal.raw.as_deref().unwrap_or("0").to_owned()
                }
                _ => {
                    return Err(Error::internal(
                        "fixed class field reached the computed-key path",
                    ));
                }
            })
        };
        // Pinned QuickJS rejects only syntactically fixed constructor and
        // prototype fields; computed keys canonicalizing to either stay valid.
        if let Some(key) = fixed.as_deref() {
            if key == "constructor" || key == "prototype" {
                return Err(Error::syntax("invalid field name", span));
            }
        }
        // QuickJS commits an unescaped `async` key to the async-method
        // path whenever the same-line next token is not one of the five
        // property continuations (`:` `,` `}` `(` `=`), so `async;` and
        // friends never become a field. OXC parses them as fields; the
        // same-line scan restores the rejection.
        if let PropertyKey::StaticIdentifier(identifier) = &field.key {
            if identifier.name.as_str() == "async" && !field.computed {
                let escaped = self
                    .lexer
                    .source()
                    .get(field.key.span().start as usize..)
                    .is_some_and(|text| text.starts_with('\\'));
                if !escaped {
                    let rest = &self.lexer.source()[field.key.span().end as usize..];
                    let same_line = rest.find(|c: char| c == '\n' || c == '\r');
                    let next = rest.trim_start();
                    let continues_property = next.starts_with(':')
                        || next.starts_with(',')
                        || next.starts_with('}')
                        || next.starts_with('(')
                        || next.starts_with('=');
                    let before_line_end = same_line
                        .is_some_and(|end| rest[..end].trim().len() > 0)
                        || (same_line.is_none() && rest.trim().len() > 0);
                    if !continues_property && before_line_end {
                        return Err(Error::syntax("invalid property name", span));
                    }
                }
            }
        }

        let child = self.ensure_oxc_class_initializer(elements, is_static, span)?;

        // Computed keys evaluate now, in the class scope, and store into a
        // hidden const binding the initializer child reads back.
        let hidden = if field.computed {
            let count = if is_static {
                &mut elements.static_computed_count
            } else {
                &mut elements.instance_computed_count
            };
            *count = count
                .checked_add(1)
                .ok_or_else(|| Error::internal("too many class fields"))?;
            let hidden = if is_static {
                self.names.intern(&format!("<static_computed_field>{count}"))
            } else {
                self.names.intern(&format!("<computed_field>{count}"))
            };
            let key = field
                .key
                .as_expression()
                .ok_or_else(|| Error::internal("computed class field key is not an expression"))?;
            self.lower_oxc_expression(key)?;
            self.emit_instruction(Instruction::ToPropKey)?;
            self.register_lexical_binding(hidden, span, span, true, false)?;
            self.emit_identifier(hidden, span, IdentifierAccess::Initialize)?;
            Some(hidden)
        } else {
            None
        };

        let parent = self.current_function;
        self.current_function = child;
        self.current_ir_mut().context.in_function_body = true;
        self.emit_instruction(Instruction::PushThis)?;
        if let Some(hidden) = hidden {
            self.emit_identifier(hidden, span, IdentifierAccess::Get)?;
        }
        if let Some(value) = &field.value {
            self.lower_oxc_expression(value)?;
        } else {
            self.emit_instruction(Instruction::Undefined)?;
        }
        if let Some(key) = fixed {
            let key = self.add_constant(IrConstant::Primitive(Value::String(
                JsString::try_from_utf8(&key)?,
            )))?;
            self.emit_instruction(Instruction::DefineField(key))?;
        } else {
            self.emit_instruction(Instruction::DefineFieldComputed)?;
        }
        self.emit_instruction(Instruction::Drop)?;
        self.current_function = parent;
        Ok(())
    }

    /// Close and install the instance initializer closure:
    /// MakeClosure; InstallClassInstanceInitializer on (ctor, proto).
    fn finish_oxc_class_instance_initializer(
        &mut self,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let Some(child) = elements.instance_initializer.take() else {
            return Ok(());
        };
        let parent = self.current_function;
        self.current_function = child;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::Return)?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        self.emit(IrOp::MakeClosure(constant))?;
        self.emit_instruction(Instruction::InstallClassInstanceInitializer)?;
        Ok(())
    }

    /// Close and run the static initializer closure: MakeClosure;
    /// RunClassStaticInitializer on (ctor, closure).
    fn finish_oxc_class_static_initializer(
        &mut self,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let Some(child) = elements.static_initializer.take() else {
            return Ok(());
        };
        let parent = self.current_function;
        self.current_function = child;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::Return)?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        self.emit(IrOp::MakeClosure(constant))?;
        self.emit_instruction(Instruction::RunClassStaticInitializer)?;
        Ok(())
    }

    /// Register one class-private method binding in the ClassPrivate scope,
    /// allocating its local cell. Rejects duplicates with QuickJS's message.
    fn register_oxc_private_binding(
        &mut self,
        name: NameId,
        span: Span,
        is_static: bool,
    ) -> Result<u16, Error> {
        self.register_oxc_private_binding_with_kind(
            name,
            span,
            crate::engine::compiler::model::bindings::BindingKind::PrivateMethod { is_static },
        )
    }

    fn register_oxc_private_binding_with_kind(
        &mut self,
        name: NameId,
        span: Span,
        kind: crate::engine::compiler::model::bindings::BindingKind,
    ) -> Result<u16, Error> {
        use crate::engine::compiler::model::bindings::{
            BindingKind, BindingStorage,
        };
        use crate::engine::compiler::model::scope::ScopeKind;
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;

        let scope = self.current_ir().context.current_scope;
        if self
            .current_ir()
            .scopes
            .get(scope.index())
            .is_none_or(|scope| scope.kind != ScopeKind::ClassPrivate)
        {
            return Err(Error::internal(
                "private field declaration escaped the class-private scope",
            ));
        }
        if self.current_ir().binding_id_in_scope(scope, name).is_some() {
            return Err(Error::syntax(
                "private class field is already defined",
                span,
            ));
        }
        let function = self.current_ir_mut();
        if function.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(
                Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span),
            );
        }
        let local = u16::try_from(function.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        function.locals.push(name);
        function.ir.add_binding(
            scope,
            scope,
            name,
            BindingStorage::Local(local),
            kind,
            Some(span),
        );
        Ok(local)
    }

    fn lower_oxc_new(&mut self, expression: &NewExpression<'_>) -> Result<(), Error> {
        use crate::engine::code::bytecode::ApplyKind;

        let has_spread = expression.arguments.iter().any(|a| a.as_expression().is_none());

        self.lower_oxc_expression(&expression.callee)?;
        self.emit_instruction(Instruction::Dup)?;

        if has_spread {
            let prefix_count = expression.arguments.iter()
                .take_while(|a| a.as_expression().is_some())
                .count();
            for arg in expression.arguments.iter().take(prefix_count) {
                self.lower_oxc_expression(arg.as_expression().unwrap())?;
            }
            let prefix = u16::try_from(prefix_count)
                .map_err(|_| Error::internal("too many prefix args before spread"))?;
            self.emit_instruction(Instruction::ArrayFrom(prefix))?;
            self.emit_instruction(Instruction::PushI32(prefix as i32))?;
            for arg in expression.arguments.iter().skip(prefix_count) {
                if let Some(expr) = arg.as_expression() {
                    self.lower_oxc_expression(expr)?;
                    self.emit_instruction(Instruction::DefineArrayEl)?;
                    self.emit_instruction(Instruction::Inc)?;
                } else {
                    let Argument::SpreadElement(spread) = arg else { unreachable!() };
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction(Instruction::Append)?;
                }
            }
            self.emit_instruction(Instruction::Drop)?;
            self.emit_instruction(Instruction::Perm3)?;
            self.emit_instruction_at(
                Instruction::Apply(ApplyKind::Construct),
                self.oxc_offset(expression.span.start)?,
            )?;
        } else {
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many constructor arguments"))?;
            for argument in &expression.arguments {
                self.lower_oxc_expression(argument.as_expression().unwrap())?;
            }
            let paren_pos = self
                .lexer
                .source()
                .get(expression.callee.span().end as usize..expression.span.end as usize)
                .and_then(|s| s.find('('))
                .map(|i| expression.callee.span().end + i as u32)
                .unwrap_or(expression.span.start);
            self.emit_instruction_at(
                Instruction::Construct(count),
                self.oxc_offset(paren_pos)?,
            )?;
        }
        Ok(())
    }

    fn lower_oxc_function_declaration(&mut self, function: &Function<'_>) -> Result<(), Error> {
        // Module-body function declarations publish link-time initializers
        // instead of body bytecode (legacy parse_module_function_declaration).
        // Blocks inside module code keep the ordinary scoped path below.
        if matches!(self.current_ir().kind, FunctionKind::Module)
            && self.current_ir().context.current_scope == self.current_ir().body_scope
        {
            return self.lower_oxc_module_function_declaration(
                function,
                ModuleDeclarationExport::None,
            );
        }
        let identifier = function.id.as_ref().ok_or_else(|| {
            Error::syntax(
                "function declaration requires a name",
                self.oxc_span(function.span).unwrap_or_default(),
            )
        })?;
        let name = self.names.intern(identifier.name.as_str());
        let span = self.oxc_span(identifier.span)?;
        // `yield` lexes as a contextual keyword in generator context and as
        // a reserved word in strict code; in both spellings a declaration
        // cannot take it as a name. QuickJS reports the missing function
        // name.
        if identifier.name.as_str() == "yield"
            && (self.current_ir().strict
                || matches!(
                    self.current_ir().execution_kind,
                    BytecodeFunctionKind::Generator | BytecodeFunctionKind::AsyncGenerator
                ))
        {
            return Err(Error::syntax("function name expected", span));
        }
        if self.current_ir().strict && matches!(identifier.name.as_str(), "eval" | "arguments") {
            return Err(Error::syntax("invalid function name in strict code", span));
        }
        // Eval-root function declarations follow the eval declaration
        // model (legacy parse_eval_program_function_declaration): the
        // child function lowers first, then Global/Local/Dynamic modes
        // publish through their own environments.
        if matches!(self.current_ir().kind, FunctionKind::Eval(_))
            && self.current_ir().context.current_scope == self.current_ir().body_scope
        {
            return self.lower_oxc_eval_function_declaration(function, name, span);
        }
        // Block-scoped function declarations in any non-body scope follow
        // the scoped-function model: a lexical binding in the block plus
        // an Annex B publish to the enclosing var scope when eligible.
        if self.current_ir().context.current_scope != self.current_ir().body_scope {
            let scope = self.current_ir().context.current_scope;
            if let Some(parent_scope) = self.current_ir().scopes[scope.index()].parent
                && self.current_ir().scopes[scope.index()].kind == ScopeKind::Block
                && self.current_ir().scopes[parent_scope.index()].kind == ScopeKind::Catch
                && self.current_ir().binding_id_in_scope(parent_scope, name).is_some()
            {
                return Err(Error::syntax(
                    "invalid redefinition of lexical identifier",
                    span,
                ));
            }
            return self.lower_oxc_eval_scoped_function_declaration(function, name, span);
        }
        // Annex B.3.2 duplicate rule: a function declaration in a
        // non-var scope is lexical for redeclaration purposes. QuickJS
        // rejects a second same-name declaration in the same block or
        // switch scope unless both are synchronous ordinary functions in
        // sloppy mode. The declaration still publishes through the var
        // binding below, which is the simplified oxc-lowering behavior
        // the passing function-declaration suites rely on.
        let non_ordinary = function.r#async || function.generator;
        let current_scope = self.current_ir().context.current_scope;
        if current_scope != self.current_ir().var_scope {
            if let Some(index) = self
                .annex_b_scoped_declarations
                .iter()
                .rposition(|entry| {
                    entry.0 == self.current_function
                        && entry.1 == current_scope
                        && entry.2 == name
                })
            {
                let prior_non_ordinary = self.annex_b_scoped_declarations[index].3;
                let duplicate_ordinary = !prior_non_ordinary && !non_ordinary;
                if self.current_ir().strict || !duplicate_ordinary {
                    return Err(Error::syntax(
                        "invalid redefinition of lexical identifier",
                        span,
                    ));
                }
            }
            self.annex_b_scoped_declarations
                .push((self.current_function, current_scope, name, non_ordinary));
        }
        if matches!(self.current_ir().kind, FunctionKind::Script) {
            let function_ir = &mut self.functions[self.current_function];
            if function_ir.ir.binding_in_scope(function_ir.ir.var_scope, name).is_none() {
                function_ir.ir.add_binding(
                    function_ir.ir.var_scope,
                    function_ir.context.current_scope,
                    name,
                    BindingStorage::Global,
                    BindingKind::Normal,
                    Some(span),
                );
            }
            let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
            self.current_ir_mut().push_global_declaration(
                crate::engine::compiler::model::bindings::IrGlobalDeclaration {
                    name,
                    is_lexical: false,
                    is_const: false,
                    function_constant: Some(constant),
                    closure_index: None,
                },
            );
            return Ok(());
        }
        self.register_var_binding(name, span, span)?;
        let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
        if false {
        } else {
            let binding = self
                .current_ir()
                .binding_id_in_scope(self.current_ir().var_scope, name)
                .ok_or_else(|| {
                    Error::internal("OXC function declaration binding was not registered")
                })?;
            let function = self.current_ir_mut();
            if let Some(existing) = function
                .hoisted_functions
                .iter_mut()
                .find(|entry| entry.binding == binding)
            {
                existing.constant = constant;
            } else {
                function.hoisted_functions.push(
                    crate::engine::compiler::model::bindings::IrHoistedFunction {
                        binding,
                        constant,
                    },
                );
            }
        }
        Ok(())
    }

    fn lower_oxc_program_labelled_function_declaration(
        &mut self,
        function: &Function<'_>,
    ) -> Result<(), Error> {
        let identifier = function.id.as_ref().ok_or_else(|| {
            Error::syntax(
                "function declaration requires a name",
                self.oxc_span(function.span).unwrap_or_default(),
            )
        })?;
        let name = self.names.intern(identifier.name.as_str());
        let span = self.oxc_span(identifier.span)?;
        let body_scope = self.current_ir().body_scope;
        let var_scope = self.current_ir().var_scope;
        let conflicts_body_var = self
            .current_ir()
            .binding_in_scope(var_scope, name)
            .is_some_and(|b| b.declaration_scope == body_scope);
        let conflicts_body_lex = self.current_ir().binding_in_scope(body_scope, name).is_some();
        if conflicts_body_var || conflicts_body_lex {
            return Err(Error::syntax(
                "invalid redefinition of global identifier",
                span,
            ));
        }
        self.register_var_binding(name, span, span)?;
        let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
        self.emit(IrOp::MakeClosure(constant))?;
        self.emit_instruction(Instruction::Dup)?;
        self.emit_identifier(name, span, IdentifierAccess::Put)?;
        self.emit_identifier(name, span, IdentifierAccess::Put)?;
        Ok(())
    }

    /// Lower a block-scoped function declaration inside an eval root
    /// (legacy parse_scoped_function_declaration). The binding is
    /// lexical in the block; the Annex B publish writes through the
    /// eval's global/dynamic environment.
    fn lower_oxc_eval_scoped_function_declaration(
        &mut self,
        function: &Function<'_>,
        name: NameId,
        span: Span,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{IrAnnexBinding, IrScopedFunction};

        let lexical_only = function.r#async || function.generator;
        // The eligibility scan runs before the block binding exists, so
        // it walks caller scopes only (legacy prepare_scoped_function).
        let create_annex_binding = !lexical_only && self.scoped_function_is_annex_b_eligible(name);
        let binding = self.register_scoped_function_binding(name, span, lexical_only)?;
        let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
        let annex_binding = if create_annex_binding {
            Some(self.ensure_annex_b_binding(name, span)?)
        } else {
            None
        };
        let authored_closure = self.emit(IrOp::MakeClosure(constant))?;
        if annex_binding.is_some() {
            self.emit_instruction(Instruction::Dup)?;
            let root_scope = self.current_ir().var_scope;
            let access = if annex_binding == Some(IrAnnexBinding::Dynamic) {
                IdentifierAccess::Put
            } else {
                IdentifierAccess::AnnexBPut
            };
            self.emit_identifier_inherited(name, span, root_scope, access)?;
        }
        self.emit_instruction(Instruction::Drop)?;
        self.current_ir_mut().scoped_functions.push(IrScopedFunction {
            binding,
            constant,
            authored_closure,
        });
        Ok(())
    }

    /// Register the block-local lexical binding for a scoped function
    /// declaration (legacy register_scoped_function_binding). A second
    /// synchronous ordinary function in sloppy mode allocates a fresh
    /// binding; anything else conflicts.
    fn register_scoped_function_binding(
        &mut self,
        name: NameId,
        declaration_span: Span,
        lexical_only: bool,
    ) -> Result<BindingId, Error> {
        use crate::engine::compiler::model::bindings::BindingId;
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;

        let scope = self.current_ir().context.current_scope;
        if let Some(record) = self.current_ir().binding_in_scope(self.current_ir().var_scope, name)
            && matches!(record.kind, BindingKind::Normal)
            && self.current_ir().scope_is_within(record.declaration_scope, scope)
        {
            return Err(Error::syntax(
                "invalid redefinition of a variable",
                declaration_span,
            ));
        }
        if let Some(existing) = self.current_ir().binding_id_in_scope(scope, name) {
            let existing = &self.current_ir().bindings[existing.0];
            let duplicate_ordinary_function =
                existing.is_scoped_function && !existing.is_scoped_generator && !lexical_only;
            if self.current_ir().strict || !duplicate_ordinary_function {
                return Err(Error::syntax(
                    "invalid redefinition of lexical identifier",
                    declaration_span,
                ));
            }

            let function = self.current_ir_mut();
            if function.locals.len() >= MAX_LOCAL_VARIABLES {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables")
                        .with_span(declaration_span),
                );
            }
            let index = u16::try_from(function.locals.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
            function.locals.push(name);
            let binding = function.ir.add_binding(
                scope,
                scope,
                name,
                BindingStorage::Local(index),
                BindingKind::Lexical { is_const: false },
                Some(declaration_span),
            );
            function.bindings[binding.0].is_scoped_function = true;
            function.bindings[binding.0].is_scoped_generator = lexical_only;
            return Ok(binding);
        }

        self.register_lexical_binding(name, declaration_span, declaration_span, false, false)?;
        let binding = self
            .current_ir()
            .binding_id_in_scope(scope, name)
            .ok_or_else(|| Error::internal("scoped function binding was not registered"))?;
        self.current_ir_mut().bindings[binding.0].is_scoped_function = true;
        self.current_ir_mut().bindings[binding.0].is_scoped_generator = lexical_only;
        Ok(binding)
    }

    /// Annex B.3.2 eligibility scan (legacy
    /// scoped_function_is_annex_b_eligible): strict mode, parameter
    /// names and intervening lexicals block the synthetic var publish.
    fn scoped_function_is_annex_b_eligible(&self, name: NameId) -> bool {
        use crate::engine::compiler::model::bindings::BindingKind;

        let function = self.current_ir();
        if function.strict {
            return false;
        }
        if (matches!(function.kind, FunctionKind::Ordinary | FunctionKind::Method)
            && self.names.lookup("arguments") == Some(name))
            || (matches!(
                function.kind,
                FunctionKind::Ordinary | FunctionKind::Method | FunctionKind::Arrow
            ) && function.parameter_names.contains(&name))
        {
            return false;
        }

        let mut scope = function.context.current_scope;
        loop {
            if let Some(binding) = function.binding_in_scope(scope, name)
                && matches!(binding.kind, BindingKind::Lexical { .. })
            {
                // Annex B.3.5 treats a simple catch parameter as
                // compatible with the synthetic outer var: the scan
                // skips it while looking for a blocking lexical.
                if binding.is_catch_parameter {
                    let Some(parent) = function.scopes[scope.index()].parent else {
                        break;
                    };
                    scope = parent;
                    continue;
                }
                if matches!(function.kind, FunctionKind::Eval(_))
                    && matches!(binding.storage, BindingStorage::External(_))
                {
                    let Some(parent) = function.scopes[scope.index()].parent else {
                        break;
                    };
                    scope = parent;
                    continue;
                }
                let masked_program_lexical = matches!(function.kind, FunctionKind::Script)
                    && scope == function.body_scope
                    && matches!(function.scopes[scope.index()].kind, ScopeKind::ProgramBody)
                    && function.first_global_declaration_is_normal(name);
                if !masked_program_lexical {
                    return false;
                }
            }
            let Some(parent) = function.scopes[scope.index()].parent else {
                break;
            };
            scope = parent;
        }
        true
    }

    /// Resolve or create the var-environment binding an Annex B publish
    /// writes through (legacy ensure_annex_b_binding). Eval roots with a
    /// dynamic environment record an eval declaration instead.
    fn ensure_annex_b_binding(
        &mut self,
        name: NameId,
        declaration_span: Span,
    ) -> Result<IrAnnexBinding, Error> {
        use crate::engine::compiler::model::bindings::{
            BindingKind, BindingStorage, EvalDeclarationMode, EvalDeclarationTarget,
            EvalDeclarationValue, IrAnnexBinding, IrBinding, IrEvalDeclaration,
            IrGlobalDeclaration,
        };
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;

        let eval_mode = if matches!(self.current_ir().kind, FunctionKind::Eval(_)) {
            Some(self.current_eval_declaration_mode()?)
        } else {
            None
        };

        if let Some(EvalDeclarationMode::Dynamic(object)) = eval_mode {
            let target = self.eval_dynamic_declaration_target(name, object)?;
            self.current_ir_mut()
                .eval_declarations
                .push(IrEvalDeclaration {
                    name,
                    target,
                    value: EvalDeclarationValue::Undefined,
                });
            return match target {
                EvalDeclarationTarget::Dynamic(_) => Ok(IrAnnexBinding::Dynamic),
                EvalDeclarationTarget::External { index, .. } => {
                    let function = self.current_ir();
                    let binding = function.scopes[function.var_scope.index()]
                        .bindings
                        .iter()
                        .copied()
                        .find(|binding| {
                            function.bindings[binding.0].storage == BindingStorage::External(index)
                        })
                        .ok_or_else(|| {
                            Error::internal("Annex B external target has no binding identity")
                        })?;
                    Ok(IrAnnexBinding::Static(binding))
                }
            };
        }

        let function = &mut self.functions[self.current_function];
        let root = function.var_scope;
        let global =
            matches!(function.kind, FunctionKind::Script) || eval_mode == Some(EvalDeclarationMode::Global);
        if eval_mode == Some(EvalDeclarationMode::Global)
            && function
                .external_bindings
                .iter()
                .find(|binding| binding.name.to_utf8_lossy() == self.names.name(name))
                .is_some_and(|binding| binding.is_lexical && !binding.is_catch_parameter)
            && function.eval_redeclaration.is_none()
        {
            function.eval_redeclaration = Some(name);
        }
        if global {
            function.push_global_declaration(IrGlobalDeclaration {
                name,
                is_lexical: false,
                is_const: false,
                function_constant: None,
                closure_index: None,
            });
        }
        let fits = |binding: &IrBinding| match (function.kind, eval_mode) {
            (FunctionKind::Script, _) => binding.storage == BindingStorage::Global,
            (FunctionKind::Module, _) => false,
            (FunctionKind::Ordinary | FunctionKind::Method | FunctionKind::Arrow, _) => {
                matches!(binding.storage, BindingStorage::Local(_))
            }
            (FunctionKind::Eval(_), Some(EvalDeclarationMode::Global)) => {
                binding.storage == BindingStorage::Global
            }
            (FunctionKind::Eval(_), Some(EvalDeclarationMode::Local)) => {
                matches!(binding.storage, BindingStorage::Local(_))
            }
            (FunctionKind::Eval(_), Some(EvalDeclarationMode::Dynamic(_)))
            | (FunctionKind::Eval(_), None) => false,
        };
        let scope = &function.scopes[root.index()];
        let existing = scope
            .binding_named(name, &function.bindings)
            .and_then(|last| {
                if fits(&function.bindings[last.0]) {
                    return Some(last);
                }
                scope.bindings.iter().rev().copied().find(|binding| {
                    let binding = &function.bindings[binding.0];
                    binding.name == name && fits(binding)
                })
            });
        if let Some(binding) = existing {
            if function.bindings[binding.0].kind != BindingKind::Normal {
                return Err(Error::internal(
                    "Annex B declaration found a malformed function-root binding",
                ));
            }
            return Ok(IrAnnexBinding::Static(binding));
        }

        let storage = if global {
            BindingStorage::Global
        } else {
            if function.locals.len() >= MAX_LOCAL_VARIABLES {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables")
                        .with_span(declaration_span),
                );
            }
            let index = u16::try_from(function.locals.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
            function.locals.push(name);
            BindingStorage::Local(index)
        };
        let binding = function.ir.add_binding(
            root,
            root,
            name,
            storage,
            BindingKind::Normal,
            Some(declaration_span),
        );
        function.bindings[binding.0].is_annex_b = true;
        Ok(IrAnnexBinding::Static(binding))
    }

    /// Lower a function declaration at an eval root body scope (legacy
    /// parse_eval_program_function_declaration). The child function is
    /// lowered first; Global mode appends a global declaration, Local
    /// mode registers the binding and hoists the constant, Dynamic mode
    /// records a function-valued eval declaration.
    fn lower_oxc_eval_function_declaration(
        &mut self,
        function: &Function<'_>,
        name: NameId,
        span: Span,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{
            BindingKind, BindingStorage, EvalDeclarationMode, EvalDeclarationValue,
            IrEvalDeclaration, IrGlobalDeclaration, IrHoistedFunction,
        };

        let conflict_span = span;
        let current = self.current_ir();
        if current
            .binding_id_in_scope(current.body_scope, name)
            .is_some_and(|binding| {
                matches!(current.bindings[binding.0].kind, BindingKind::Lexical { .. })
            })
        {
            return Err(Error::syntax(
                "invalid redefinition of lexical identifier",
                conflict_span,
            ));
        }
        let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
        match self.current_eval_declaration_mode()? {
            EvalDeclarationMode::Global => {
                let function = &mut self.functions[self.current_function];
                function.push_global_declaration(IrGlobalDeclaration {
                    name,
                    is_lexical: false,
                    is_const: false,
                    function_constant: Some(constant),
                    closure_index: None,
                });
                let caller_lexical_conflict = function
                    .external_bindings
                    .iter()
                    .find(|binding| binding.name.to_utf8_lossy() == self.names.name(name))
                    .is_some_and(|binding| binding.is_lexical && !binding.is_catch_parameter);
                if caller_lexical_conflict && function.eval_redeclaration.is_none() {
                    function.eval_redeclaration = Some(name);
                }
                let has_global = function.scopes[function.var_scope.index()]
                    .bindings
                    .iter()
                    .copied()
                    .any(|binding| {
                        let binding = &function.bindings[binding.0];
                        binding.name == name && binding.storage == BindingStorage::Global
                    });
                if !has_global {
                    function.ir.add_binding(
                        function.ir.var_scope,
                        function.context.current_scope,
                        name,
                        BindingStorage::Global,
                        BindingKind::Normal,
                        Some(span),
                    );
                }
            }
            EvalDeclarationMode::Local => {
                self.register_eval_var_binding(name, span, conflict_span)?;
                let function = self.current_ir_mut();
                let binding = function.scopes[function.var_scope.index()]
                    .bindings
                    .iter()
                    .rev()
                    .copied()
                    .find(|binding| {
                        let binding = &function.bindings[binding.0];
                        binding.name == name
                            && !matches!(binding.storage, BindingStorage::External(_))
                    })
                    .ok_or_else(|| {
                        Error::internal("eval-local function binding was not registered")
                    })?;
                if let Some(existing) = function
                    .hoisted_functions
                    .iter_mut()
                    .find(|hoist| hoist.binding == binding)
                {
                    existing.constant = constant;
                } else {
                    function.hoisted_functions.push(IrHoistedFunction { binding, constant });
                }
            }
            EvalDeclarationMode::Dynamic(object) => {
                let target = self.eval_dynamic_declaration_target(name, object)?;
                self.current_ir_mut()
                    .eval_declarations
                    .push(IrEvalDeclaration {
                        name,
                        target,
                        value: EvalDeclarationValue::Function(constant),
                    });
            }
        }
        Ok(())
    }

    fn lower_oxc_function(
        &mut self,
        function: &Function<'_>,
        kind: FunctionKind,
    ) -> Result<u32, Error> {
        let parent = self.current_function;
        let parent_scope = self.current_ir().context.current_scope;
        let child = self.functions.len();
        let function_name = function
            .id
            .as_ref()
            .map(|id| self.names.intern(id.name.as_str()));
        let strict = self.current_ir().strict
            || function.body.as_ref().is_some_and(|body| {
                body.directives
                    .iter()
                    .any(|d| d.directive.as_str() == "use strict")
            });
        // Class members carry their definition role before the builder is
        // created: constructor flags participate in FunctionBuilder
        // validation, and super capability checks run while the member
        // body is still being lowered.
        let class_role = self
            .pending_oxc_class_role
            .take()
            .unwrap_or(OxcClassFunctionRole::NotInClass);
        let class_constructor = matches!(
            class_role,
            OxcClassFunctionRole::BaseConstructor | OxcClassFunctionRole::DerivedConstructor
        );
        let derived_class_constructor =
            matches!(class_role, OxcClassFunctionRole::DerivedConstructor);
        let super_capabilities = match kind {
            FunctionKind::Method if derived_class_constructor => {
                SuperCapabilities::CALL_AND_PROPERTY
            }
            FunctionKind::Method => SuperCapabilities::PROPERTY,
            _ => SuperCapabilities::NONE,
        };
        // A member (MethodDefinition/ObjectProperty) span starts at its
        // modifiers, while the inner Function span starts at the open
        // paren. Neither points at the async keyword QuickJS pins the
        // source info to, so the member lowering queued the keyword
        // span here. The span field names the keyword alone; the
        // definition and range start at it.
        let async_container = self.pending_oxc_async_container.take();
        let source_start = async_container.map_or(function.span.start, |span| span.start);
        let source_end = function.span.end;
        let source_span = match async_container {
            Some(keyword) => self.oxc_span(keyword)?,
            None => self.oxc_span(function.span)?,
        };
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope: parent_scope,
            }),
            kind,
            FunctionSourceInfo {
                span: source_span,
                definition: self.oxc_offset(source_start)?,
                range: Some(
                    self.oxc_offset(source_start)?..self.oxc_offset(source_end)?,
                ),
            },
            FunctionIrOptions {
                function_name,
                private_name_binding: matches!(function.r#type, FunctionType::FunctionExpression)
                    && matches!(kind, FunctionKind::Ordinary)
                    && function_name.is_some(),
                class_constructor,
                derived_class_constructor,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict,
                super_capabilities,
            },
            &mut self.names,
        )?);
        self.functions[child].execution_kind = match (function.r#async, function.generator) {
            (false, false) => BytecodeFunctionKind::Normal,
            (false, true) => BytecodeFunctionKind::Generator,
            (true, false) => BytecodeFunctionKind::Async,
            (true, true) => BytecodeFunctionKind::AsyncGenerator,
        };
        self.current_function = child;
        let function_span = self.oxc_span(function.span)?;
        let result = (|| {
            // Legacy pre-scan (parenthesized_parameter_scan): one top-level
            // default in the formal list activates QuickJS's parentless
            // parameter environment before any formal is registered. The
            // activation replaces the provisional body-scope entry op with
            // the parameter-scope entry op, so the class-constructor guard
            // below lands right after it (legacy guard_at position).
            let has_top_level_default = function
                .params
                .items
                .iter()
                .any(|item| matches!(item.pattern.kind, BindingPatternKind::AssignmentPattern(_)));
            if has_top_level_default {
                let bound_name_count = count_parameter_bound_names(&function.params);
                self.activate_parameter_environment_from_scan(
                    Some(bound_name_count),
                    function_span,
                )?;
            }
            // Class-constructor guard, QuickJS-ordered: after the parameter
            // scope entry, before every initializer.
            if class_constructor {
                self.emit_instruction(Instruction::CheckCtor)?;
                if !derived_class_constructor {
                    self.emit_instruction(Instruction::PushThis)?;
                    self.emit_instruction(Instruction::PushActiveFunction)?;
                    self.emit_instruction(Instruction::CallClassInstanceInitializer)?;
                    self.emit_instruction(Instruction::Drop)?;
                }
            }
            // Interleaved per formal (legacy parse_function_decl2):
            // registration and initializer bytecode in source order, so a
            // default initializer observes the parameter bindings of every
            // earlier formal.
            if function.params.items.len() + usize::from(function.params.rest.is_some())
                > crate::engine::compiler::MAX_LOCAL_VARIABLES
            {
                return Err(Error::new(
                    ErrorKind::JsInternal,
                    "too many arguments",
                ));
            }
            for parameter in &function.params.items {
                match &parameter.pattern.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        self.register_plain_identifier_parameter(
                            name,
                            self.oxc_span(identifier.span)?,
                        )?;
                    }
                    BindingPatternKind::AssignmentPattern(assignment) => {
                        match &assignment.left.kind {
                            BindingPatternKind::BindingIdentifier(identifier) => {
                                // Legacy parse_default_identifier_parameter:
                                // the formal registers its argument slot and
                                // parameter local, then the default check
                                // emits both paths into one InitializeLocal.
                                let name = self.names.intern(identifier.name.as_str());
                                let span = self.oxc_span(identifier.span)?;
                                self.lower_oxc_default_identifier_parameter(
                                    name,
                                    span,
                                    &assignment.right,
                                )?;
                            }
                            _ => {
                                // Pattern formal with a top-level default
                                // (legacy parse_parameter_binding_pattern +
                                // parse_parameter_binding_pattern_value).
                                self.activate_pattern_parameter_initialization()?;
                                let argument = self.append_pattern_parameter(
                                    self.oxc_span(parameter.pattern.span())?,
                                )?;
                                self.emit_instruction(Instruction::GetArg(argument))?;
                                let value_depth = self.current_ir().context.stack_depth;
                                self.emit_instruction(Instruction::Dup)?;
                                self.emit_instruction(Instruction::Undefined)?;
                                self.emit_instruction(Instruction::StrictEq)?;
                                let use_initializer =
                                    self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
                                let assignment_target = self.current_ir().ops.len();
                                let pattern_lexical =
                                    self.current_ir().parameter_scope.is_some();
                                self.lower_oxc_binding_pattern(
                                    &assignment.left,
                                    pattern_lexical,
                                    false,
                                )?;
                                // The pattern assignment consumed the value.
                                self.current_ir_mut().context.stack_depth = value_depth - 1;
                                let done = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                                let initializer_target = self.current_ir().ops.len();
                                self.patch_jump(use_initializer, initializer_target)?;
                                self.current_ir_mut().context.stack_depth = value_depth;
                                self.emit_instruction(Instruction::Drop)?;
                                self.lower_oxc_expression(&assignment.right)?;
                                self.emit_instruction(Instruction::Goto(
                                    u32::try_from(assignment_target)
                                        .map_err(|_| Error::internal("out of memory"))?,
                                ))?;
                                let done_target = self.current_ir().ops.len();
                                self.patch_jump(done, done_target)?;
                                self.current_ir_mut().context.stack_depth = value_depth - 1;
                                self.finish_pattern_parameter_length(argument, true)?;
                            }
                        }
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        if self.current_ir().parameter_scope.is_some() {
                            // Pattern formal inside a defaulted parameter
                            // list: destructuring runs in the parameter
                            // scope; the finish pass migrates every leaf
                            // into a body local.
                            self.activate_pattern_parameter_initialization()?;
                            let argument = self.append_pattern_parameter(
                                self.oxc_span(parameter.pattern.span())?,
                            )?;
                            self.emit_instruction(Instruction::GetArg(argument))?;
                            self.lower_oxc_binding_pattern(&parameter.pattern, true, false)?;
                            self.finish_pattern_parameter_length(argument, false)?;
                        } else {
                            // No top-level default anywhere in the list:
                            // keep the simplified oxc path (destructuring in
                            // the authored body scope).
                            let anon_index = self.current_ir().parameters.len();
                            let anon = self.names.intern(&format!("*param{}*", anon_index));
                            self.register_plain_identifier_parameter(
                                anon,
                                self.oxc_span(parameter.pattern.span())?,
                            )?;
                            let argument = u16::try_from(anon_index)
                                .map_err(|_| Error::internal("param index overflow"))?;
                            self.emit_instruction(Instruction::GetArg(argument))?;
                            self.lower_oxc_binding_pattern(&parameter.pattern, false, false)?;
                        }
                    }
                }
            }
            if let Some(rest) = &function.params.rest {
                match &rest.argument.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        self.register_rest_identifier_parameter(
                            name,
                            self.oxc_span(rest.span)?,
                        )?;
                    }
                    _ => {
                        return self.oxc_unsupported(rest.span, "destructuring rest parameters");
                    }
                }
            }
            // Legacy duplicate-parameter validation: strict or non-simple
            // lists reject repeated names across every binding kind, and
            // methods enforce the UniqueFormalParameters early error even
            // in sloppy code (QuickJS reject_duplicate_parameters).
            {
                let current = self.current_ir();
                if strict
                    || !current.has_simple_parameter_list
                    || matches!(kind, FunctionKind::Method)
                {
                    for (index, parameter) in current.parameter_names.iter().enumerate() {
                        if current.parameter_names[..index].contains(parameter) {
                            return Err(Error::syntax(
                                "duplicate argument names not allowed in this context",
                                function_span,
                            ));
                        }
                    }
                }
            }
            // A derived constructor resolves this/super through its own
            // pseudo-bindings (old frontend allocated them after the whole
            // parameter list was parsed, keeping the pre-scan's local
            // reservation intact).
            if derived_class_constructor {
                self.functions[child].allocate_derived_constructor_pseudo_bindings(&mut self.names)?;
            }
            // Legacy finish_identifier_parameter_environment: pattern-local
            // copies into body locals, the ParameterInitializationEnd
            // marker, then the body scope entry.
            self.finish_identifier_parameter_environment()?;
            if function.generator {
                self.insert_generator_initial_yield()?;
            }            self.current_ir_mut().context.in_function_body = true;
            let body = function
                .body
                .as_ref()
                .ok_or_else(|| Error::internal("OXC function has no body"))?;
            self.lower_oxc_statements(&body.statements, StatementCompletion::Discard)?;
            self.emit_instruction(Instruction::Undefined)?;
            if derived_class_constructor {
                let this_local = self.current_ir().this_local.ok_or_else(|| {
                    Error::internal("derived constructor has no this binding")
                })?;
                self.emit_instruction(Instruction::ReturnDerived(this_local))?;
            } else {
                self.emit_instruction(Instruction::Return)?;
            }
            self.functions[child].finish_parsing()?;
            Ok(())
        })();
        self.current_function = parent;
        result?;
        self.add_constant(IrConstant::Child(child))
    }

    fn lower_oxc_arrow(&mut self, arrow: &ArrowFunctionExpression<'_>) -> Result<(), Error> {
        let parent = self.current_function;
        let parent_scope = self.current_ir().context.current_scope;
        let child = self.functions.len();
        let strict = self.current_ir().strict
            || arrow
                .body
                .directives
                .iter()
                .any(|d| d.directive.as_str() == "use strict");
        // An async arrow's OXC span starts at the async keyword, so the
        // QuickJS source info points at it directly. The span field
        // names the keyword alone; definition and range start at it and
        // the range ends with the arrow body.
        let source_span = if arrow.r#async {
            let keyword = self
                .find_async_keyword(arrow.span)?
                .ok_or_else(|| Error::internal("async arrow lost its keyword"))?;
            self.oxc_span(keyword)?
        } else {
            self.oxc_span(arrow.span)?
        };
        let source_start = arrow.span.start;
        let source_end = arrow.span.end;
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope: parent_scope,
            }),
            FunctionKind::Arrow,
            FunctionSourceInfo {
                span: source_span,
                definition: self.oxc_offset(source_start)?,
                range: Some(
                    self.oxc_offset(source_start)?..self.oxc_offset(source_end)?,
                ),
            },
            FunctionIrOptions {
                function_name: None,
                private_name_binding: false,
                class_constructor: false,
                derived_class_constructor: false,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict,
                // Arrows authenticate super through the enclosing function:
                // they own no pseudo bindings, so both capabilities relay
                // from the parent (QuickJS's parse_arrow_function_with_kind).
                super_capabilities: SuperCapabilities {
                    super_call_allowed: self.functions[parent].super_call_allowed,
                    super_allowed: self.functions[parent].super_allowed,
                },
            },
            &mut self.names,
        )?);
        self.functions[child].execution_kind = if arrow.r#async {
            BytecodeFunctionKind::Async
        } else {
            BytecodeFunctionKind::Normal
        };
        self.functions[child].arguments_forbidden = self.functions[parent].arguments_forbidden;
        self.current_function = child;
        let result = (|| {
            // Legacy pre-scan: one top-level default in the formal list
            // activates QuickJS's parentless parameter environment before
            // any formal is registered (parenthesized_parameter_scan).
            let has_top_level_default = arrow
                .params
                .items
                .iter()
                .any(|item| matches!(item.pattern.kind, BindingPatternKind::AssignmentPattern(_)));
            let arrow_span = self.oxc_span(arrow.span)?;
            if has_top_level_default {
                let bound_name_count = count_parameter_bound_names(&arrow.params);
                self.activate_parameter_environment_from_scan(
                    Some(bound_name_count),
                    arrow_span,
                )?;
            }
            if arrow.r#async && arrow.params.items.len() == 1 {
                if let BindingPatternKind::BindingIdentifier(identifier) =
                    &arrow.params.items[0].pattern.kind
                {
                    if identifier.name.as_str() == "yield" {
                        let source = self.lexer.source();
                        let parenthesized = source
                            .get(arrow.params.span.start as usize..arrow.params.span.start as usize + 1)
                            == Some("(");
                        let parent_yield_active = self.functions[parent].strict
                            || matches!(
                                self.functions[parent].execution_kind,
                                BytecodeFunctionKind::Generator
                                    | BytecodeFunctionKind::AsyncGenerator
                            );
                        if !parenthesized && parent_yield_active {
                            let before = source
                                .get(..arrow.span.start as usize)
                                .unwrap_or("")
                                .trim_end();
                            let message = if before.ends_with('=') {
                                "expecting ','"
                            } else {
                                "expecting ';'"
                            };
                            return Err(Error::syntax(message, self.oxc_span(identifier.span)?));
                        }
                    }
                }
            }
            if arrow.params.items.len() + usize::from(arrow.params.rest.is_some())
                > crate::engine::compiler::MAX_LOCAL_VARIABLES
            {
                return Err(Error::new(
                    ErrorKind::JsInternal,
                    "too many arguments",
                ));
            }
            for parameter in &arrow.params.items {
                match &parameter.pattern.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        self.register_plain_identifier_parameter(
                            name,
                            self.oxc_span(identifier.span)?,
                        )?;
                    }
                    BindingPatternKind::AssignmentPattern(assignment) => {
                        match &assignment.left.kind {
                            BindingPatternKind::BindingIdentifier(identifier) => {
                                // Legacy parse_default_identifier_parameter:
                                // the formal registers its argument slot and
                                // parameter local, then the default check
                                // emits both paths into one InitializeLocal.
                                let name = self.names.intern(identifier.name.as_str());
                                let span = self.oxc_span(identifier.span)?;
                                self.lower_oxc_default_identifier_parameter(
                                    name,
                                    span,
                                    &assignment.right,
                                )?;
                            }
                            _ => {
                                // Pattern formal with a top-level default.
                                self.activate_pattern_parameter_initialization()?;
                                let argument = self.append_pattern_parameter(
                                    self.oxc_span(parameter.pattern.span())?,
                                )?;
                                self.emit_instruction(Instruction::GetArg(argument))?;
                                let value_depth = self.current_ir().context.stack_depth;
                                self.emit_instruction(Instruction::Dup)?;
                                self.emit_instruction(Instruction::Undefined)?;
                                self.emit_instruction(Instruction::StrictEq)?;
                                let use_initializer =
                                    self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
                                let assignment_target = self.current_ir().ops.len();
                                let pattern_lexical =
                                    self.current_ir().parameter_scope.is_some();
                                self.lower_oxc_binding_pattern(
                                    &assignment.left,
                                    pattern_lexical,
                                    false,
                                )?;
                                // The pattern assignment consumed the value.
                                self.current_ir_mut().context.stack_depth = value_depth - 1;
                                let done = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                                let initializer_target = self.current_ir().ops.len();
                                self.patch_jump(use_initializer, initializer_target)?;
                                self.current_ir_mut().context.stack_depth = value_depth;
                                self.emit_instruction(Instruction::Drop)?;
                                self.lower_oxc_expression(&assignment.right)?;
                                self.emit_instruction(Instruction::Goto(
                                    u32::try_from(assignment_target)
                                        .map_err(|_| Error::internal("out of memory"))?,
                                ))?;
                                let done_target = self.current_ir().ops.len();
                                self.patch_jump(done, done_target)?;
                                self.current_ir_mut().context.stack_depth = value_depth - 1;
                                self.finish_pattern_parameter_length(argument, true)?;
                            }
                        }
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        if self.current_ir().parameter_scope.is_some() {
                            // Pattern formal inside a defaulted parameter
                            // list: destructuring runs in the parameter
                            // scope; the finish pass migrates every leaf
                            // into a body local.
                            self.activate_pattern_parameter_initialization()?;
                            let argument = self.append_pattern_parameter(
                                self.oxc_span(parameter.pattern.span())?,
                            )?;
                            self.emit_instruction(Instruction::GetArg(argument))?;
                            self.lower_oxc_binding_pattern(&parameter.pattern, true, false)?;
                            self.finish_pattern_parameter_length(argument, false)?;
                        } else {
                            // No top-level default anywhere in the list:
                            // keep the simplified oxc path (destructuring in
                            // the authored body scope).
                            let anon_index = self.current_ir().parameters.len();
                            let anon = self.names.intern(&format!("*param{}*", anon_index));
                            self.register_plain_identifier_parameter(
                                anon,
                                self.oxc_span(parameter.pattern.span())?,
                            )?;
                            let argument = u16::try_from(anon_index)
                                .map_err(|_| Error::internal("param index overflow"))?;
                            self.emit_instruction(Instruction::GetArg(argument))?;
                            self.lower_oxc_binding_pattern(&parameter.pattern, false, false)?;
                        }
                    }
                }
            }
            if let Some(rest) = &arrow.params.rest {
                match &rest.argument.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        self.register_rest_identifier_parameter(
                            name,
                            self.oxc_span(rest.span)?,
                        )?;
                    }
                    _ => {
                        return self.oxc_unsupported(rest.span, "destructuring rest parameters");
                    }
                }
            }
            // Arrows reject repeated parameter names in every mode
            // (QuickJS parse_arrow_function_with_kind checks the list
            // unconditionally).
            {
                let current = self.current_ir();
                for (index, parameter) in current.parameter_names.iter().enumerate() {
                    if current.parameter_names[..index].contains(parameter) {
                        return Err(Error::syntax(
                            "duplicate argument names not allowed in this context",
                            arrow_span,
                        ));
                    }
                }
            }
            // A non-simple parameter list cannot carry a use-strict
            // directive (QuickJS checks once the body starts).
            let has_simple_parameter_list = self.current_ir().has_simple_parameter_list;
            let has_use_strict = arrow
                .body
                .directives
                .iter()
                .any(|d| d.directive.as_str() == "use strict");
            if has_use_strict && !has_simple_parameter_list {
                return Err(Error::syntax(
                    "\"use strict\" not allowed in function with default or destructuring parameter",
                    arrow_span,
                ));
            }
            self.finish_identifier_parameter_environment()?;
            self.current_ir_mut().context.in_function_body = true;
            if arrow.expression {
                // Concise body: the arrow returns the expression's value.
                // OXC wraps the authored expression in a single
                // ExpressionStatement inside body.statements.
                let statement = arrow
                    .body
                    .statements
                    .first()
                    .ok_or_else(|| Error::internal("expression arrow body is empty"))?;
                let Statement::ExpressionStatement(expression) = statement else {
                    return Err(Error::internal(
                        "expression arrow body is not an expression statement",
                    ));
                };
                self.lower_oxc_expression(&expression.expression)?;
                self.emit_instruction(Instruction::Return)?;
            } else {
                self.lower_oxc_statements(&arrow.body.statements, StatementCompletion::Discard)?;
                self.emit_instruction(Instruction::Undefined)?;
                self.emit_instruction(Instruction::Return)?;
            }
            self.functions[child].finish_parsing()?;
            Ok(())
        })();
        self.current_function = parent;
        result?;
        let constant = self.add_constant(IrConstant::Child(child))?;
        self.emit(IrOp::MakeClosure(constant))?;
        Ok(())
    }
    fn emit_value_at(&mut self, value: Value, site: Option<SourceOffset>) -> Result<(), Error> {
        self.emit_value_with_site(value, site)
    }

    fn emit_atom_string_at(&mut self, value: JsString, site: SourceOffset) -> Result<(), Error> {
        let index = self.add_constant(
            crate::engine::compiler::model::ir::IrConstant::AtomString(value),
        )?;
        self.emit_with_site(IrOp::PushConstant(index), Some(site))
            .map(|_| ())
    }

    // === OXC-only Parser helpers ===
    
    pub(in crate::engine::compiler) fn identifier_text(&self, _identifier: &crate::engine::compiler::lexer::Identifier<'source>) -> &'source str {
        "" // OXC doesn't use lexer tokens
    }

    /// The declaration mode of the current eval root (legacy
    /// current_eval_declaration_mode). Strict eval keeps declarations
    /// local; indirect eval and a global-targeted caller write global
    /// declarations; a sloppy direct eval with an external variable
    /// object writes dynamic declarations through it.
    pub(in crate::engine::compiler) fn current_eval_declaration_mode(
        &self,
    ) -> Result<crate::engine::compiler::model::bindings::EvalDeclarationMode, Error> {
        use crate::engine::compiler::model::bindings::EvalDeclarationMode;
        use crate::engine::code::function::metadata::EvalCallerVariableTarget;
        use crate::engine::code::bytecode::EvalVariableSource;
        use crate::engine::code::function::metadata::ClosureVariableKind;

        let function = self.current_ir();
        let FunctionKind::Eval(kind) = function.kind else {
            return Err(Error::internal(
                "eval declaration mode requested outside an eval root",
            ));
        };
        if function.strict {
            return Ok(EvalDeclarationMode::Local);
        }
        match kind {
            crate::engine::code::function::metadata::EvalKind::Indirect => {
                Ok(EvalDeclarationMode::Global)
            }
            crate::engine::code::function::metadata::EvalKind::Direct => {
                match function.eval_caller_profile.variable_target {
                    EvalCallerVariableTarget::Global => Ok(EvalDeclarationMode::Global),
                    EvalCallerVariableTarget::ExternalBinding(index) => function
                        .external_bindings
                        .get(usize::from(index))
                        .filter(|binding| {
                            matches!(
                                binding.kind,
                                ClosureVariableKind::EvalVariableObject
                                    | ClosureVariableKind::ArgEvalVariableObject
                            ) && !binding.is_lexical
                                && !binding.is_const
                                && !binding.is_catch_parameter
                        })
                        .map(|_| {
                            EvalDeclarationMode::Dynamic(EvalVariableSource::Closure(index))
                        })
                        .ok_or_else(|| {
                            Error::internal("eval caller variable target is not authenticated")
                        }),
                    EvalCallerVariableTarget::StrictLocal => Err(Error::internal(
                        "sloppy eval root retained a strict-local variable target",
                    )),
                }
            }
            crate::engine::code::function::metadata::EvalKind::None => Err(Error::internal(
                "eval root has no eval kind",
            )),
        }
    }

    /// Resolve which environment a dynamic eval declaration writes
    /// (legacy eval_dynamic_declaration_target): the first external
    /// binding with the name before the variable object wins; the
    /// variable object itself is the fallback target.
    fn eval_dynamic_declaration_target(
        &mut self,
        name: NameId,
        object: crate::engine::code::bytecode::EvalVariableSource,
    ) -> Result<crate::engine::compiler::model::bindings::EvalDeclarationTarget, Error> {
        use crate::engine::compiler::model::bindings::{
            binding_kind_from_closure_flags, EvalDeclarationTarget,
        };
        use crate::engine::code::bytecode::EvalVariableSource;
        use crate::engine::code::function::metadata::ClosureVariableKind;

        let EvalVariableSource::Closure(object_index) = object else {
            return Err(Error::internal(
                "eval root declaration targeted a non-external variable object",
            ));
        };
        let external_bindings = self.current_ir().external_bindings.clone();
        for (index, binding) in external_bindings.iter().enumerate() {
            let index = u16::try_from(index)
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many closure variables"))?;
            if index == object_index {
                if !matches!(
                    binding.kind,
                    ClosureVariableKind::EvalVariableObject
                        | ClosureVariableKind::ArgEvalVariableObject
                ) {
                    return Err(Error::internal(
                        "eval variable object external index changed",
                    ));
                }
                return Ok(EvalDeclarationTarget::Dynamic(object));
            }
            if binding.name.to_utf8_lossy() != self.names.name(name) {
                continue;
            }
            if binding.is_lexical
                && !binding.is_catch_parameter
                && self.current_ir().eval_redeclaration.is_none()
            {
                self.current_ir_mut().eval_redeclaration = Some(name);
            }
            let kind = binding_kind_from_closure_flags(
                binding.kind,
                binding.is_lexical,
                binding.is_const,
            )
            .ok_or_else(|| Error::internal("eval caller binding flags are inconsistent"))?;
            return Ok(EvalDeclarationTarget::External { index, kind });
        }
        Err(Error::internal(
            "sloppy direct eval has no variable object external",
        ))
    }

    /// Register an eval-root var declaration (legacy
    /// register_eval_var_binding). Dynamic mode records the declaration;
    /// local mode allocates a frame binding; global mode publishes a
    /// global declaration and tracks caller lexical conflicts.
    pub(in crate::engine::compiler) fn register_eval_var_binding(
        &mut self,
        name: NameId,
        declaration_span: Span,
        conflict_span: Span,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{
            BindingKind, BindingStorage, EvalDeclarationMode, EvalDeclarationValue,
            IrEvalDeclaration, IrGlobalDeclaration,
        };
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;

        let mode = self.current_eval_declaration_mode()?;
        let function = self.current_ir();
        if let Some((_, binding)) =
            function.binding_id_from_scope(function.context.current_scope, name)
        {
            let binding = &function.bindings[binding.0];
            if matches!(binding.kind, BindingKind::Lexical { .. })
                && !matches!(binding.storage, BindingStorage::External(_))
                && !binding.is_catch_parameter
            {
                return Err(Error::syntax(
                    "invalid redefinition of lexical identifier",
                    conflict_span,
                ));
            }
        }

        match mode {
            EvalDeclarationMode::Dynamic(object) => {
                let target = self.eval_dynamic_declaration_target(name, object)?;
                self.current_ir_mut()
                    .eval_declarations
                    .push(IrEvalDeclaration {
                        name,
                        target,
                        value: EvalDeclarationValue::Undefined,
                    });
                Ok(())
            }
            EvalDeclarationMode::Local => {
                let function = self.current_ir_mut();
                let existing = function.scopes[function.var_scope.index()]
                    .bindings
                    .iter()
                    .rev()
                    .copied()
                    .find(|binding| {
                        let binding = &function.bindings[binding.0];
                        binding.name == name
                            && !matches!(binding.storage, BindingStorage::External(_))
                    });
                if existing.is_some() {
                    return Ok(());
                }
                if function.locals.len() >= MAX_LOCAL_VARIABLES {
                    return Err(
                        Error::new(ErrorKind::JsInternal, "too many local variables")
                            .with_span(declaration_span),
                    );
                }
                let index = u16::try_from(function.locals.len())
                    .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
                function.locals.push(name);
                function.ir.add_binding(
                    function.ir.var_scope,
                    function.context.current_scope,
                    name,
                    BindingStorage::Local(index),
                    BindingKind::Normal,
                    Some(declaration_span),
                );
                Ok(())
            }
            EvalDeclarationMode::Global => {
                let function = &mut self.functions[self.current_function];
                function.push_global_declaration(IrGlobalDeclaration {
                    name,
                    is_lexical: false,
                    is_const: false,
                    function_constant: None,
                    closure_index: None,
                });
                let caller_lexical_conflict = function
                    .external_bindings
                    .iter()
                    .find(|binding| binding.name.to_utf8_lossy() == self.names.name(name))
                    .is_some_and(|binding| binding.is_lexical && !binding.is_catch_parameter);
                if caller_lexical_conflict && function.eval_redeclaration.is_none() {
                    function.eval_redeclaration = Some(name);
                }
                let existing = function.scopes[function.var_scope.index()]
                    .bindings
                    .iter()
                    .rev()
                    .copied()
                    .find(|binding| {
                        let binding = &function.bindings[binding.0];
                        binding.name == name && binding.storage == BindingStorage::Global
                    });
                if existing.is_none() {
                    function.ir.add_binding(
                        function.ir.var_scope,
                        function.context.current_scope,
                        name,
                        BindingStorage::Global,
                        BindingKind::Normal,
                        Some(declaration_span),
                    );
                }
                Ok(())
            }
        }
    }

    pub(in crate::engine::compiler) fn register_var_binding(&mut self, name: NameId, declaration_span: Span, _conflict_span: Span) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        if self.names.name(name) == "await"
            && self.current_ir().context.in_class_static_block
        {
            return Err(Error::syntax(
                "unexpected 'await' keyword",
                declaration_span,
            ));
        }
        use crate::engine::compiler::model::ir::function::FunctionKind;
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;

        // Eval root: follow the eval declaration model (legacy
        // register_var_binding dispatched Eval before every other kind).
        // A sloppy direct eval never allocates an ordinary frame var.
        if matches!(self.current_ir().kind, FunctionKind::Eval(_)) {
            return self.register_eval_var_binding(name, declaration_span, _conflict_span);
        }

        // Module root: register into the IrModule record as a module-global
        // binding (Var origin), including import collisions. Ported from the
        // legacy register_var_declaration's FunctionKind::Module branch.
        if matches!(self.current_ir().kind, FunctionKind::Module) {
            if let Some((_, binding)) = self
                .current_ir()
                .binding_id_from_scope(self.current_ir().context.current_scope, name)
            {
                let BindingStorage::Module(module_binding) =
                    self.current_ir().bindings[binding.0].storage
                else {
                    return Err(Error::internal(
                        "module declaration resolved to non-module storage",
                    ));
                };
                if self
                    .module
                    .as_ref()
                    .and_then(|module| module.binding(module_binding).ok())
                    .and_then(|binding| binding.declaration)
                    .is_some_and(|declaration| {
                        matches!(declaration, module::ModuleDeclarationOrigin::Lexical { .. })
                    })
                {
                    return Err(Error::syntax(
                        "invalid redefinition of lexical identifier",
                        _conflict_span,
                    ));
                }
            }
            if let Some(existing) = self
                .current_ir()
                .binding_id_in_scope(self.current_ir().var_scope, name)
            {
                let BindingStorage::Module(module_binding) =
                    self.current_ir().bindings[existing.0].storage
                else {
                    return Err(Error::internal("module var resolved to non-module storage"));
                };
                let first_declaration = self
                    .module
                    .as_ref()
                    .and_then(|module| module.binding(module_binding).ok())
                    .is_some_and(|binding| binding.declaration.is_none());
                if first_declaration {
                    let declaration_scope = self.current_ir().context.current_scope;
                    let function = self.current_ir_mut();
                    let binding_record = function
                        .bindings
                        .get_mut(existing.0)
                        .ok_or_else(|| Error::internal("module var binding moved"))?;
                    binding_record.declaration_scope = declaration_scope;
                    binding_record.declaration_span = Some(declaration_span);
                }
                let module_binding = self.add_module_binding(
                    name,
                    module::ModuleDeclarationOrigin::Var,
                )?;
                self.export_module_declaration(name, module_binding, declaration_span)?;
                return Ok(());
            }
            let module_binding = self.add_module_binding(
                name,
                module::ModuleDeclarationOrigin::Var,
            )?;
            let function = self.current_ir_mut();
            function.ir.add_binding(
                function.ir.var_scope,
                function.context.current_scope,
                name,
                BindingStorage::Module(module_binding),
                BindingKind::Normal,
                Some(declaration_span),
            );
            self.export_module_declaration(name, module_binding, declaration_span)?;
            return Ok(());
        }

        let function = &mut self.functions[self.current_function];

        // Walk from current_scope up to body_scope checking for conflicting lexical bindings
        {
            let mut cursor = function.context.current_scope;
            loop {
                if let Some(existing) = function.ir.binding_in_scope(cursor, name)
                    && matches!(existing.kind, BindingKind::Lexical { .. })
                    && !existing.is_catch_parameter
                {
                    return Err(Error::syntax(
                        "invalid redefinition of lexical identifier",
                        declaration_span,
                    ));
                }
                if cursor == function.ir.body_scope {
                    break;
                }
                let Some(parent) = function.ir.scopes[cursor.index()].parent else {
                    break;
                };
                cursor = parent;
            }
        }

        // Script global: push source-ordered global_declaration entry; keep first var_scope binding
        if matches!(function.kind, FunctionKind::Script) {
            use crate::engine::compiler::model::bindings::IrGlobalDeclaration;
            function.ir.push_global_declaration(IrGlobalDeclaration {
                name,
                is_lexical: false,
                is_const: false,
                function_constant: None,
                closure_index: None,
            });
            if function.ir.binding_in_scope(function.ir.var_scope, name).is_none() {
                function.ir.add_binding(
                    function.ir.var_scope,
                    function.context.current_scope,
                    name,
                    BindingStorage::Global,
                    BindingKind::Normal,
                    Some(declaration_span),
                );
            }
            return Ok(());
        }

        // Function scope: already registered? skip (var hoisting)
        if function.ir.binding_in_scope(function.ir.var_scope, name).is_some() {
            return Ok(());
        }

        if function.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many local variables").with_span(declaration_span));
        }
        let index = u16::try_from(function.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        function.locals.push(name);
        function.ir.add_binding(
            function.ir.var_scope,
            function.context.current_scope,
            name,
            BindingStorage::Local(index),
            BindingKind::Normal,
            Some(declaration_span),
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_lexical_binding(&mut self, name: NameId, span: Span, _decl_site: Span, is_const: bool, _in_for: bool) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        if self.names.name(name) == "await"
            && self.current_ir().context.in_class_static_block
        {
            return Err(Error::syntax(
                "unexpected 'await' keyword",
                span,
            ));
        }
        use crate::engine::compiler::model::scope::ScopeKind;
        use crate::engine::compiler::model::ir::function::FunctionKind;
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;

        // Module root: register into the IrModule record as a module-global
        // binding. Ported from the legacy register_lexical_binding's
        // FunctionKind::Module branch (register_lexical_binding_in_scope).
        let module_scope = self.current_ir().context.current_scope;
        let is_module_body = matches!(
            self.current_ir().scopes[module_scope.index()].kind,
            ScopeKind::ProgramBody
        ) && matches!(self.current_ir().kind, FunctionKind::Module)
            && module_scope == self.current_ir().body_scope;
        if is_module_body {
            let result = self.register_module_lexical_binding(name, span, is_const);
            // QuickJS keeps module-body lexical declarations in its global
            // variable table, so a conflict there is a global redefinition.
            return match result {
                Err(error)
                    if error.message() == "invalid redefinition of lexical identifier" =>
                {
                    Err(Error::syntax(
                        "invalid redefinition of global identifier",
                        error.span().unwrap_or(span),
                    ))
                }
                result => result,
            };
        }

        let name_str = self.names.name(name);
        let function = &mut self.functions[self.current_function];
        let scope = function.context.current_scope;
        let scope_kind = function.scopes[scope.index()].kind;
        if name_str == "let" && !matches!(scope_kind, ScopeKind::Catch) {
            return Err(Error::syntax(
                "'let' is not a valid lexical identifier",
                span,
            ));
        }
        if function.strict
            && matches!(name_str, "eval" | "arguments")
            && !matches!(scope_kind, ScopeKind::Catch)
        {
            return Err(Error::syntax(
                "invalid variable name in strict mode",
                span,
            ));
        }

        // Parameter-environment pattern leaves route through the legacy
        // pattern binding model (register_pattern_parameter_binding) so the
        // finish pass can copy them into body locals.
        if function.pattern_parameter_initialization
            && function.parameter_scope.is_some_and(|scope| function.context.current_scope == scope)
        {
            return self.register_pattern_parameter_binding(name, span, span);
        }

        // Eval-body scope: a lexical conflicts with every var/function
        // declaration the eval root has already recorded (legacy
        // register_lexical_binding_in_scope's is_eval_body check).
        let is_eval_body = matches!(scope_kind, ScopeKind::ProgramBody)
            && matches!(function.kind, FunctionKind::Eval(_))
            && scope == function.body_scope;
        if is_eval_body
            && (function
                .eval_declarations
                .iter()
                .any(|declaration| declaration.name == name)
                || function.first_global_declaration_of(name, false).is_some())
        {
            return Err(Error::syntax(
                "invalid redefinition of lexical identifier",
                span,
            ));
        }

        // Global script-body scope: add as Global storage with global_declaration entry
        let is_script_global = matches!(scope_kind, ScopeKind::ProgramBody)
            && matches!(function.kind, FunctionKind::Script)
            && scope == function.body_scope;
        if is_script_global {
            if function.ir.binding_id_in_scope(scope, name).is_some() {
                return Err(Error::syntax(
                    "invalid redefinition of lexical identifier",
                    span,
                ));
            }
            if function
                .ir
                .binding_in_scope(function.ir.var_scope, name)
                .is_some_and(|record| !record.is_annex_b)
            {
                return Err(Error::syntax(
                    "invalid redefinition of global identifier",
                    span,
                ));
            }
            use crate::engine::compiler::model::bindings::IrGlobalDeclaration;
            function.ir.push_global_declaration(IrGlobalDeclaration {
                name,
                is_lexical: true,
                is_const,
                function_constant: None,
                closure_index: None,
            });
            function.ir.add_binding(
                scope, scope, name,
                BindingStorage::Global,
                BindingKind::Lexical { is_const },
                Some(span),
            );
            return Ok(());
        }

        // Check for redefinition in the same scope (or in the enclosing Catch parameter scope)
        if function.ir.binding_id_in_scope(scope, name).is_some() {
            return Err(Error::syntax(
                "invalid redefinition of lexical identifier",
                span,
            ));
        }
        if matches!(scope_kind, ScopeKind::Block)
            && let Some(parent_scope) = function.ir.scopes[scope.index()].parent
            && function.ir.scopes[parent_scope.index()].kind == ScopeKind::Catch
            && function.ir.binding_id_in_scope(parent_scope, name).is_some()
        {
            return Err(Error::syntax(
                "invalid redefinition of lexical identifier",
                span,
            ));
        }

        // Check for redefinition of a var/parameter binding whose declaration
        // is within this lexical scope (or parameter in body_scope).
        if let Some(record) = function.ir.binding_in_scope(function.ir.var_scope, name) {
            if matches!(record.storage, BindingStorage::Argument(_)) && scope == function.ir.body_scope {
                return Err(Error::syntax(
                    "invalid redefinition of parameter name",
                    span,
                ));
            }
            if matches!(record.kind, BindingKind::Normal)
                && function.scope_is_within(record.declaration_scope, scope)
            {
                let msg = if matches!(record.storage, BindingStorage::Module(_)) {
                    "invalid redefinition of module identifier"
                } else if matches!(function.kind, FunctionKind::Script) {
                    "invalid redefinition of global identifier"
                } else {
                    "invalid redefinition of a variable"
                };
                return Err(Error::syntax(msg, span));
            }
        }

        // Allocate a new local slot
        if function.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span));
        }
        let index = u16::try_from(function.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        function.locals.push(name);
        function.ir.add_binding(
            scope, scope, name,
            BindingStorage::Local(index),
            BindingKind::Lexical { is_const },
            Some(span),
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_plain_identifier_parameter(&mut self, name: NameId, span: Span) -> Result<(), Error> {
        let argument = self.append_identifier_parameter(name, span)?;
        if self.current_ir().defined_argument_count == usize::from(argument) {
            self.current_ir_mut().defined_argument_count += 1;
        }
        if self.current_ir().parameter_scope.is_some() {
            let local = self.allocate_parameter_local(argument, span)?;
            self.emit_instruction(Instruction::GetArg(argument))?;
            self.emit_instruction(Instruction::InitializeLocal(local))?;
        }
        Ok(())
    }

    /// Add one physical argument input without deciding where authored reads
    /// resolve. A later default may promote every source binding to the
    /// independent parameter environment while retaining these slots as the
    /// call-frame input ABI. (Legacy parser/parameters.rs port.)
    pub(in crate::engine::compiler) fn append_identifier_parameter(&mut self, name: NameId, span: Span) -> Result<u16, Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;
        let function = self.current_ir_mut();
        if function.parameter_scope.is_some()
            && function
                .parameter_names
                .iter()
                .any(|parameter| parameter == &name)
        {
            return Err(Error::syntax(
                "duplicate parameter names not allowed in this context",
                span,
            ));
        }
        if function.parameters.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many arguments").with_span(span));
        }
        let index = u16::try_from(function.parameters.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
        function.parameters.push(Some(name));
        function.parameter_argument_locals.push(None);
        function.parameter_names.push(name);
        function.ir.add_binding(
            function.ir.var_scope,
            function.ir.var_scope,
            name,
            BindingStorage::Argument(index),
            BindingKind::Normal,
            None,
        );
        Ok(index)
    }

    /// Reserve QuickJS's unnamed physical argument slot for one authored
    /// BindingPattern. (Legacy parser/parameters.rs port.)
    pub(in crate::engine::compiler) fn append_pattern_parameter(&mut self, span: Span) -> Result<u16, Error> {
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;
        let function = self.current_ir_mut();
        if function.parameters.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many arguments").with_span(span));
        }
        let index = u16::try_from(function.parameters.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
        function.parameters.push(None);
        function.parameter_argument_locals.push(None);
        function.has_simple_parameter_list = false;
        Ok(index)
    }

    /// Mark the pattern-parameter initialization phase. With a parameter
    /// environment this only flips the flag; the var-scope branch of the
    /// legacy parser (FunctionRoot destructuring without any top-level
    /// default) is kept on the simplified oxc path and never reaches this.
    pub(in crate::engine::compiler) fn activate_pattern_parameter_initialization(&mut self) -> Result<(), Error> {
        let function = self.current_ir_mut();
        if function.pattern_parameter_initialization {
            return Ok(());
        }
        if let Some(parameter_scope) = function.parameter_scope {
            if function.context.current_scope != parameter_scope {
                return Err(Error::internal(
                    "pattern parameter escaped its parameter environment",
                ));
            }
            function.pattern_parameter_initialization = true;
            return Ok(());
        }
        // Unreachable on the oxc path: no-default pattern lists keep the
        // simplified body-scope destructuring.
        Err(Error::internal(
            "pattern parameter initialization without a parameter environment",
        ))
    }

    /// Register one BindingPattern leaf inside the parameter environment:
    /// a parameter-scope Lexical local plus a pattern-copy record for the
    /// body migration at finish time. (Legacy port.)
    pub(in crate::engine::compiler) fn register_pattern_parameter_binding(&mut self, name: NameId, declaration_span: Span, conflict_span: Span) -> Result<(), Error> {
        use crate::engine::compiler::model::ir::function::IrParameterPatternBinding;
        let expected_scope = self
            .current_ir()
            .parameter_scope
            .unwrap_or(self.current_ir().ir.var_scope);
        if !self.current_ir().pattern_parameter_initialization
            || self.current_ir().context.current_scope != expected_scope
        {
            return Err(Error::internal(
                "pattern parameter binding escaped its initialization phase",
            ));
        }
        if self.current_ir().parameter_names.contains(&name) {
            return Err(Error::syntax(
                "duplicate parameter names not allowed in this context",
                conflict_span,
            ));
        }
        self.current_ir_mut().parameter_names.push(name);
        if self.current_ir().parameter_scope.is_none() {
            return self.register_var_binding(name, declaration_span, conflict_span);
        }

        let parameter_local = self.allocate_parameter_binding_local(name, declaration_span)?;
        self.current_ir_mut()
            .parameter_pattern_bindings
            .push(IrParameterPatternBinding {
                name,
                parameter_local,
                body_local: None,
                declaration_span,
            });
        Ok(())
    }

    /// Allocate a parameter-scope Lexical local, honoring the pre-scan
    /// reservation. (Legacy port.)
    pub(in crate::engine::compiler) fn allocate_parameter_binding_local(&mut self, name: NameId, span: Span) -> Result<u16, Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;
        let function = self.current_ir_mut();
        let parameter_scope = function
            .parameter_scope
            .ok_or_else(|| Error::internal("parameter local has no parameter scope"))?;
        let local = if let Some(reserved) = function.parameter_local_reservation_count {
            let cell = function.parameter_locals.len();
            if cell >= reserved || function.locals.get(cell).is_none() {
                return Err(Error::internal(
                    "parameter binding exceeded its pre-scan reservation",
                ));
            }
            function.locals[cell] = name;
            u16::try_from(cell)
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?
        } else {
            if function.locals.len() >= MAX_LOCAL_VARIABLES {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span),
                );
            }
            let local = u16::try_from(function.locals.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
            function.locals.push(name);
            local
        };
        function.parameter_locals.push(local);
        function.ir.add_binding(
            parameter_scope,
            parameter_scope,
            name,
            BindingStorage::Local(local),
            BindingKind::Lexical { is_const: false },
            Some(span),
        );
        Ok(local)
    }

    /// Allocate the parameter-scope local backing one argument input.
    /// (Legacy port.)
    pub(in crate::engine::compiler) fn allocate_parameter_local(&mut self, argument: u16, span: Span) -> Result<u16, Error> {
        let argument_index = usize::from(argument);
        let name = self
            .current_ir()
            .parameters
            .get(argument_index)
            .and_then(Clone::clone)
            .ok_or_else(|| Error::internal("parameter local referenced an unnamed argument"))?;
        if self
            .current_ir()
            .parameter_argument_locals
            .get(argument_index)
            .is_none_or(Option::is_some)
        {
            return Err(Error::internal(
                "parameter argument cell was allocated more than once",
            ));
        }
        let local = self.allocate_parameter_binding_local(name, span)?;
        self.current_ir_mut().parameter_argument_locals[argument_index] = Some(local);
        Ok(local)
    }

    /// Create QuickJS's parentless argument scope. On the oxc path this is
    /// reached from the whole-list pre-scan before the first formal is
    /// lowered. (Legacy activate_parameter_environment_from_scan port.)
    pub(in crate::engine::compiler) fn activate_parameter_environment_from_scan(&mut self, bound_name_count: Option<usize>, span: Span) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::{IrScope, ScopeId, ScopeKind};
        use crate::engine::compiler::model::ir::{IrOp, SpannedIrOp};
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;
        if self.current_ir().parameter_scope.is_some() {
            return Ok(());
        }
        let function = &mut self.functions[self.current_function];
        if !matches!(
            function.kind,
            FunctionKind::Ordinary | FunctionKind::Method | FunctionKind::Arrow
        ) || !function.parameters.is_empty()
            || !function.parameter_names.is_empty()
            || function.pattern_parameter_initialization
            || function.ops.len() != 1
            || !matches!(
                function.ops.first(),
                Some(SpannedIrOp {
                    op: IrOp::EnterScope(scope),
                    pc_site: None,
                }) if *scope == function.body_scope
            )
        {
            return Err(Error::internal(
                "parameter environment pre-scan ran after formal parsing",
            ));
        }
        if let Some(bound_name_count) = bound_name_count {
            if !function.locals.is_empty()
                || bound_name_count > MAX_LOCAL_VARIABLES
                || function.parameter_local_reservation_count.is_some()
            {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span),
                );
            }
            let reserved = self.names.intern("<parameter-reserved>");
            function.locals.resize(bound_name_count, reserved);
            function.parameter_local_reservation_count = Some(bound_name_count);
        }
        function.ops.clear();
        let parameter_scope = ScopeId::new(function.scopes.len());
        function.scopes.push(IrScope {
            parent: None,
            kind: ScopeKind::Parameter,
            is_parameter_initializer: true,
            bindings: Vec::new(),
            bindings_by_name: Default::default(),
        });
        function.parameter_scope = Some(parameter_scope);
        function.context.current_scope = parameter_scope;
        function.ops.push(SpannedIrOp {
            op: IrOp::EnterScope(parameter_scope),
            pc_site: None,
        });
        Ok(())
    }

    /// Record the authored initializer cut of `Function.length` for one
    /// pattern formal. (Legacy finish_pattern_parameter_length port.)
    pub(in crate::engine::compiler) fn finish_pattern_parameter_length(&mut self, argument: u16, has_initializer: bool) -> Result<(), Error> {
        use crate::engine::code::function::metadata::ParameterDefaultSource;
        let function = self.current_ir_mut();
        if has_initializer {
            let source = if function.rest_pattern_start == Some(argument)
                && usize::from(argument) == function.parameters.len()
            {
                ParameterDefaultSource::RestPattern(argument)
            } else {
                ParameterDefaultSource::Argument(argument)
            };
            function.parameter_default_sources.push(source);
        }
        if !has_initializer && function.defined_argument_count == usize::from(argument) {
            function.defined_argument_count = function
                .defined_argument_count
                .checked_add(1)
                .ok_or_else(|| Error::new(crate::engine::api::error::ErrorKind::JsInternal, "too many arguments"))?;
        }
        Ok(())
    }

    /// Create the var-scope body local each pattern parameter copies into.
    /// (Legacy allocate_parameter_pattern_body_bindings port.)
    pub(in crate::engine::compiler) fn allocate_parameter_pattern_body_bindings(&mut self) -> Result<Vec<(u16, u16)>, Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;
        let function = self.current_ir_mut();
        let mut copies = Vec::with_capacity(function.parameter_pattern_bindings.len());
        for binding_index in 0..function.parameter_pattern_bindings.len() {
            let (name, parameter_local, declaration_span) = {
                let binding = &function.parameter_pattern_bindings[binding_index];
                (
                    binding.name,
                    binding.parameter_local,
                    binding.declaration_span,
                )
            };
            if function
                .binding_in_scope(function.ir.var_scope, name)
                .is_some()
            {
                return Err(Error::internal(
                    "parameter pattern body binding already exists",
                ));
            }
            if function.locals.len() >= MAX_LOCAL_VARIABLES {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables")
                        .with_span(declaration_span),
                );
            }
            let body_local = u16::try_from(function.locals.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
            function.locals.push(name);
            function.ir.add_binding(
                function.ir.var_scope,
                function.ir.var_scope,
                name,
                BindingStorage::Local(body_local),
                BindingKind::Normal,
                Some(declaration_span),
            );
            function.parameter_pattern_bindings[binding_index].body_local = Some(body_local);
            copies.push((parameter_local, body_local));
        }
        Ok(copies)
    }

    /// Finish the parameter environment: pattern-local copies into body
    /// locals, the ParameterInitializationEnd marker, then the body scope
    /// entry. (Legacy finish_identifier_parameter_environment port; the
    /// no-scope pattern branch stays unreachable on the oxc path.)
    pub(in crate::engine::compiler) fn finish_identifier_parameter_environment(&mut self) -> Result<(), Error> {
        use crate::engine::compiler::model::ir::{IrOp, SpannedIrOp};
        if let Some(parameter_scope) = self.current_ir().parameter_scope {
            if self.current_ir().context.current_scope != parameter_scope
                || self.current_ir().context.stack_depth != 0
            {
                return Err(Error::internal(
                    "parameter environment finished with unbalanced parser state",
                ));
            }
            let copies = self.allocate_parameter_pattern_body_bindings()?;
            for (parameter_local, body_local) in copies.into_iter().rev() {
                self.emit_instruction(Instruction::GetLocalCheck(parameter_local))?;
                self.emit_instruction(Instruction::PutLocal(body_local))?;
            }
            self.emit(IrOp::ParameterInitializationEnd)?;
            let body_scope = self.current_ir().body_scope;
            let function = self.current_ir_mut();
            function.ops.push(SpannedIrOp {
                op: IrOp::LeaveScope(parameter_scope),
                pc_site: None,
            });
            function.context.current_scope = body_scope;
            function.ops.push(SpannedIrOp {
                op: IrOp::EnterScope(body_scope),
                pc_site: None,
            });
            return Ok(());
        }
        Ok(())
    }

    /// Legacy parse_default_identifier_parameter: an identifier formal with
    /// a default lives in the parameter environment; both paths share one
    /// InitializeLocal of the chosen value into the parameter local.
    fn lower_oxc_default_identifier_parameter(&mut self, name: NameId, span: Span, default: &Expression<'_>) -> Result<(), Error> {
        use crate::engine::code::function::metadata::ParameterDefaultSource;
        let argument = self.append_identifier_parameter(name, span)?;
        self.current_ir_mut().has_simple_parameter_list = false;
        self.current_ir_mut()
            .parameter_default_sources
            .push(ParameterDefaultSource::Argument(argument));
        let local = self.allocate_parameter_local(argument, span)?;

        self.emit_instruction(Instruction::GetArg(argument))?;
        self.emit_instruction(Instruction::Dup)?;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::StrictEq)?;
        let has_value = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.emit_instruction(Instruction::Drop)?;
        self.lower_oxc_expression(default)?;
        self.emit_instruction(Instruction::Dup)?;
        self.emit_instruction(Instruction::PutArg(argument))?;
        let has_value_target = self.current_ir().ops.len();
        self.patch_jump(has_value, has_value_target)?;
        self.emit_instruction(Instruction::InitializeLocal(local))?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_rest_identifier_parameter(&mut self, name: NameId, span: Span) -> Result<(), Error> {
        let argument = self.append_identifier_parameter(name, span)?;
        self.current_ir_mut().rest_parameter = Some(argument);
        self.current_ir_mut().has_simple_parameter_list = false;
        if self.current_ir().parameter_scope.is_some() {
            let local = self.allocate_parameter_local(argument, span)?;
            self.emit_instruction(Instruction::Rest(argument))?;
            self.emit_instruction(Instruction::Dup)?;
            self.emit_instruction(Instruction::PutArg(argument))?;
            self.emit_instruction(Instruction::InitializeLocal(local))?;
        } else if self.current_ir().pattern_parameter_initialization {
            self.emit_instruction(Instruction::Rest(argument))?;
            self.emit_instruction(Instruction::PutArg(argument))?;
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn insert_generator_initial_yield(&mut self) -> Result<(), Error> {
        // The caller positions this after every parameter initializer and
        // before the first body operation, which matches QuickJS placement
        // before the authored body scope.
        self.emit_instruction(Instruction::InitialYield)?;
        Ok(())
    }

    /// Emit the shared return path for an already-evaluated value at TOS.
    /// Generator resumption uses this same path when a return(value) call is
    /// injected at a yield, so iterator and finally unwinding stays identical
    /// to an authored ReturnStatement.
    pub(in crate::engine::compiler) fn emit_return_completion(
        &mut self,
        return_span: Span,
        await_async_generator_value: bool,
    ) -> Result<(), Error> {
        use crate::engine::compiler::parser::context::BreakControlKind;
        let return_offset = SourceOffset::try_from_usize(return_span.start.byte_offset)
            .map_err(|error| Error::internal(error.to_string()))?;
        if await_async_generator_value
            && self.current_ir().execution_kind == BytecodeFunctionKind::AsyncGenerator
        {
            // Pinned QuickJS performs this await before any iterator-close
            // or finally work so a rejected return value wins with the same
            // observable ordering as an authored return.
            self.emit_instruction_at(Instruction::Await, return_offset)?;
        }
        let async_iterator_return = if self.current_ir().execution_kind
            == BytecodeFunctionKind::AsyncGenerator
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
            Some(self.add_constant(IrConstant::Primitive(Value::String(
                JsString::from_static("return"),
            )))?)
        } else {
            None
        };
        // QuickJS walks the control stack inner to outer and interleaves
        // iterator closing with finally execution. Keeping that order is
        // observable when either an iterator return method or a finally body
        // throws, and is required for nested unwind regions.
        let unwind_controls = self
            .current_ir()
            .context
            .break_controls
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, control)| {
                matches!(
                    control.kind,
                    BreakControlKind::DestructuringIterator
                        | BreakControlKind::ForOfAssignmentFragment
                        | BreakControlKind::ForOf
                        | BreakControlKind::TryFinally
                )
                .then_some((index, control.kind, control.entry_depth))
            })
            .collect::<Vec<_>>();
        for (control_index, kind, handler_depth) in unwind_controls {
            match kind {
                BreakControlKind::DestructuringIterator | BreakControlKind::ForOf => {
                    if handler_depth < 3
                        || handler_depth > self.current_ir().context.stack_depth
                    {
                        return Err(Error::internal(
                            "return unwind targeted an invalid iterator record",
                        ));
                    }
                    if let Some(return_name) = async_iterator_return {
                        // Pinned QuickJS hand-lowers async-generator return
                        // cleanup instead of relying on IteratorClose.
                        self.emit_instruction(Instruction::IteratorDetachPreserve)?;
                        self.current_ir_mut().context.stack_depth = handler_depth - 1;
                        self.emit_instruction(Instruction::GetField2(return_name))?;
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                        let missing_return =
                            self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
                        self.emit_instruction(Instruction::CallMethod(0))?;
                        self.emit_instruction(Instruction::IteratorCheckObject)?;
                        self.emit_instruction(Instruction::Await)?;
                        let close_done = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        let missing_target = self.current_ir().ops.len();
                        self.current_ir_mut().context.stack_depth = handler_depth;
                        self.patch_jump(missing_return, missing_target)?;
                        // Drop the nullish method; the common tail then drops
                        // the retained iterator or settled close result.
                        self.emit_instruction(Instruction::Drop)?;
                        let close_done_target = self.current_ir().ops.len();
                        self.patch_jump(close_done, close_done_target)?;
                        self.require_stack_depth(
                            handler_depth - 1,
                            "async-generator iterator-return branch",
                        )?;
                        self.emit_instruction(Instruction::Drop)?;
                        self.current_ir_mut().context.stack_depth = handler_depth - 2;
                    } else {
                        self.emit_instruction(Instruction::IteratorClosePreserve)?;
                        // The generic instruction effect is value preserving,
                        // but this typed form also truncates the complete
                        // iterator record and any finally operands above it.
                        self.current_ir_mut().context.stack_depth = handler_depth - 2;
                    }
                }
                BreakControlKind::ForOfAssignmentFragment => {
                    if handler_depth < 3
                        || handler_depth > self.current_ir().context.stack_depth
                    {
                        return Err(Error::internal(
                            "return unwind targeted an invalid for-of assignment record",
                        ));
                    }
                    self.emit_instruction(Instruction::IteratorDropPreserve)?;
                    // Leaving the precompiled head assignment abandons the
                    // outer record without invoking IteratorClose.
                    self.current_ir_mut().context.stack_depth = handler_depth - 2;
                }
                BreakControlKind::TryFinally => {
                    // Preserve the return value while removing everything
                    // through the nearest catch marker, then call the
                    // associated finally body.
                    self.emit_instruction(Instruction::NipCatch)?;
                    if handler_depth > self.current_ir().context.stack_depth {
                        return Err(Error::internal(
                            "return unwind targeted a deeper catch marker",
                        ));
                    }
                    self.current_ir_mut().context.stack_depth = handler_depth;
                    let gosub = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                    self.current_ir_mut().context.break_controls[control_index]
                        .finally_gosubs
                        .push(gosub);
                }
                _ => unreachable!("return unwind list contains an ordinary control"),
            }
        }
        let instruction = if self.current_ir().derived_class_constructor {
            Instruction::ReturnDerived(
                self.current_ir()
                    .this_local
                    .ok_or_else(|| Error::internal("derived constructor has no this binding"))?,
            )
        } else {
            Instruction::Return
        };
        self.emit_instruction_at(instruction, return_offset)?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn require_stack_depth(
        &self,
        expected: usize,
        construct: &str,
    ) -> Result<(), Error> {
        if self.current_ir().context.stack_depth == expected {
            Ok(())
        } else {
            Err(Error::internal(format!(
                "{construct} changed the enclosing stack depth"
            )))
        }
    }



    pub(in crate::engine::compiler) fn push_switch_control(
        &mut self,
        switch_depth: usize,
        label_name: Option<String>,
    ) -> Result<(), Error> {
        self.push_break_control(BreakControlKind::Switch, label_name, switch_depth, 1);
        Ok(())
    }

    /// QuickJS restores the outer scope level on the for-in break entry while
    /// retaining its one hidden enumeration object across local continue.
    pub(in crate::engine::compiler) fn push_for_in_control(
        &mut self,
        entry_depth: usize,
        label_name: Option<String>,
        outer_scope: crate::engine::compiler::model::scope::ScopeId,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(1)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        self.push_break_control_at(
            BreakControlKind::ForIn,
            label_name,
            outer_scope,
            record_depth,
            1,
        );
        Ok(())
    }

    /// QuickJS changes a for-of/for-await BlockEnv's scope level back to the
    /// level outside the enumeration scope. A same-loop break/continue
    /// closes the current lexical head cell while retaining the three-slot
    /// iterator record for the loop's shared next/close tail.
    pub(in crate::engine::compiler) fn push_for_of_control(
        &mut self,
        entry_depth: usize,
        label_name: Option<String>,
        outer_scope: crate::engine::compiler::model::scope::ScopeId,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(3)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        self.push_break_control_at(
            BreakControlKind::ForOf,
            label_name,
            outer_scope,
            record_depth,
            3,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn push_destructuring_iterator_control(
        &mut self,
    ) -> Result<(), Error> {
        let record_depth = self.current_ir().context.stack_depth;
        if record_depth < 3 {
            return Err(Error::internal(
                "destructuring iterator record is below the stack base",
            ));
        }
        self.push_break_control(BreakControlKind::DestructuringIterator, None, record_depth, 3);
        Ok(())
    }

    pub(in crate::engine::compiler) fn pop_destructuring_iterator_control(
        &mut self,
    ) -> Result<(), Error> {
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::DestructuringIterator
            || control.label_name.is_some()
            || control.entry_depth
                != self
                    .current_ir()
                    .context
                    .stack_depth
                    .checked_add(3)
                    .ok_or_else(|| Error::internal("stack overflow"))?
            || control.drop_count != 3
            || !control.break_jumps.is_empty()
            || !control.continue_jumps.is_empty()
            || !control.finally_gosubs.is_empty()
        {
            return Err(Error::internal(
                "destructuring iterator control stack is unbalanced",
            ));
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn push_for_of_assignment_fragment_control(
        &mut self,
        entry_depth: usize,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(3)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        self.require_stack_depth(record_depth + 1, "for-of assignment fragment entry")?;
        self.push_break_control(
            BreakControlKind::ForOfAssignmentFragment,
            None,
            record_depth,
            3,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn pop_for_of_assignment_fragment_control(
        &mut self,
        entry_depth: usize,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(3)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::ForOfAssignmentFragment
            || control.label_name.is_some()
            || control.entry_depth != record_depth
            || control.drop_count != 3
            || !control.break_jumps.is_empty()
            || !control.continue_jumps.is_empty()
            || !control.finally_gosubs.is_empty()
        {
            return Err(Error::internal(
                "for-of assignment fragment control stack is unbalanced",
            ));
        }
        Ok(())
    }

    /// Push a control recording an explicit scope, unlike push_break_control
    /// which always captures the current parser scope.
    pub(in crate::engine::compiler) fn push_break_control_at(
        &mut self,
        kind: BreakControlKind,
        label_name: Option<String>,
        scope: crate::engine::compiler::model::scope::ScopeId,
        entry_depth: usize,
        drop_count: usize,
    ) {
        self.current_ir_mut()
            .context
            .break_controls
            .push(crate::engine::compiler::parser::context::BreakControlContext {
                kind,
                label_name,
                scope,
                entry_depth,
                drop_count,
                break_jumps: Vec::new(),
                continue_jumps: Vec::new(),
                finally_gosubs: Vec::new(),
            });
    }

    pub(in crate::engine::compiler) fn push_break_control(
        &mut self,
        kind: BreakControlKind,
        label_name: Option<String>,
        entry_depth: usize,
        drop_count: usize,
    ) {
        let scope = self.current_ir().context.current_scope;
        self.push_break_control_at(kind, label_name, scope, entry_depth, drop_count);
    }
    pub(in crate::engine::compiler) fn push_loop_control(&mut self, entry: usize, label: Option<NameId>) -> &mut crate::engine::compiler::parser::context::BreakControlContext {
        use crate::engine::compiler::parser::context::{BreakControlContext, BreakControlKind};
        // Consume any pending label from an enclosing LabeledStatement
        let resolved_label = self.pending_label.take().or_else(|| {
            label.map(|n| self.names.name(n).to_owned())
        });
        let function = self.current_ir_mut();
        let scope = function.context.current_scope;
        let stack_depth = function.context.stack_depth;
        function.context.break_controls.push(BreakControlContext {
            kind: BreakControlKind::Loop,
            label_name: resolved_label,
            scope,
            entry_depth: stack_depth,
            drop_count: 0,
            break_jumps: Vec::new(),
            continue_jumps: Vec::new(),
            finally_gosubs: Vec::new(),
        });
        function.context.break_controls.last_mut().unwrap()
    }

    pub(in crate::engine::compiler) fn pop_break_control(&mut self) -> Result<crate::engine::compiler::parser::context::BreakControlContext, Error> {
        let function = self.current_ir_mut();
        function.context.break_controls.pop()
            .ok_or_else(|| Error::internal("break control stack underflow"))
    }

    pub(in crate::engine::compiler) fn directive_prologue_has_use_strict(&mut self, _inherited: bool) -> Result<bool, Error> {
        Ok(false)
    }

    pub(in crate::engine::compiler) fn relex_current_with_strict(&mut self, _strict: bool) -> Result<(), Error> {
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_script_body(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_script_body called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_module_body(&mut self) -> Result<(), Error> {
        // Should never be called - OXC uses parse_oxc entry
        Err(Error::internal("parse_module_body called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn current(&self) -> Result<&crate::engine::compiler::lexer::Token<'source>, Error> {
        Err(Error::internal("current() called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn advance(&mut self) -> Result<(), Error> {
        Err(Error::internal("advance() called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn at_eof(&mut self) -> bool {
        false
    }

    pub(in crate::engine::compiler) fn consume_punctuator(&mut self, _p: crate::engine::compiler::lexer::Punctuator) -> Result<(), Error> {
        Err(Error::internal("consume_punctuator called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn expect_punctuator(&mut self, _p: crate::engine::compiler::lexer::Punctuator) -> Result<(), Error> {
        Err(Error::internal("expect_punctuator called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn is_punctuator(&mut self, _p: crate::engine::compiler::lexer::Punctuator) -> bool {
        false
    }

    pub(in crate::engine::compiler) fn consume_statement_terminator(&mut self) -> Result<(), Error> {
        Ok(())
    }

    pub(in crate::engine::compiler) fn decode_string_literal(&mut self) -> Result<std::borrow::Cow<'source, str>, Error> {
        Err(Error::internal("decode_string_literal called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn intern_identifier(&mut self) -> Result<NameId, Error> {
        Err(Error::internal("intern_identifier called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn intern_name(&mut self, text: &str) -> NameId {
        self.names.intern(text)
    }

    pub(in crate::engine::compiler) fn is_unescaped_name(&self, _kw: crate::engine::compiler::lexer::Keyword) -> bool {
        false
    }

    pub(in crate::engine::compiler) fn parse_assignment_allow_in(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_assignment_allow_in called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_function_definition_header(&mut self, _kind: crate::engine::compiler::model::ir::function::FunctionKind, _name: Option<NameId>) -> Result<(), Error> {
        Err(Error::internal("parse_function_definition_header called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_function_definition_tail(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_function_definition_tail called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_statement_or_decl(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_statement_or_decl called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn probe_token(&self, _n: usize) -> Result<&crate::engine::compiler::lexer::Token<'source>, Error> {
        Err(Error::internal("probe_token called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn pseudo_name(&mut self, prefix: &str) -> NameId {
        self.names.intern(&format!("{}#{}", prefix, 0))
    }

    pub(in crate::engine::compiler) fn syntax_here(&mut self, msg: &str) -> Error {
        Error::syntax(msg.to_string(), SourceSpan::default())
    }

    pub(in crate::engine::compiler) fn async_function_ahead(&mut self) -> Result<bool, Error> {
        Ok(false)
    }

}

/// `export default <expr>` names its anonymous function definitions
/// before the assignment stores them in the `*default*` cell (QuickJS
/// `OP_set_name` path, legacy parse_module_default_export).
fn oxc_number_is_legacy_octal(raw: Option<&str>) -> bool {
    let Some(raw) = raw else { return false; };
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0] == b'0' && bytes[1].is_ascii_digit()
}

fn oxc_string_has_legacy_octal_escape(raw: Option<&str>) -> bool {
    let Some(raw) = raw else { return false; };
    let bytes = raw.as_bytes();
    let mut i = 1;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x5c {
            let next = bytes[i + 1];
            if (b'1'..=b'9').contains(&next) {
                return true;
            }
            if next == b'0' && i + 2 < bytes.len() && bytes[i + 2].is_ascii_digit() {
                return true;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    false
}

fn oxc_is_strict_reserved_word(name: &str) -> bool {
    matches!(
        name,
        "implements"
            | "interface"
            | "let"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "static"
            | "yield"
    )
}

fn oxc_is_anonymous_function_definition(expression: &Expression<'_>) -> bool {
    // QuickJS's default-export name pass-through survives parentheses: the
    // parenthesized expression still receives the synthetic name.
    let mut expression = expression;
    while let Expression::ParenthesizedExpression(paren) = expression {
        expression = &paren.expression;
    }
    match expression {
        Expression::FunctionExpression(function) => function.id.is_none(),
        Expression::ArrowFunctionExpression(_) => true,
        Expression::ClassExpression(class) => class.id.is_none(),
        _ => false,
    }
}

fn oxc_binary_instruction(operator: BinaryOperator) -> Option<Instruction> {
    Some(match operator {
        BinaryOperator::Addition => Instruction::Add,
        BinaryOperator::Subtraction => Instruction::Sub,
        BinaryOperator::Multiplication => Instruction::Mul,
        BinaryOperator::Division => Instruction::Div,
        BinaryOperator::Remainder => Instruction::Mod,
        BinaryOperator::Exponential => Instruction::Pow,
        BinaryOperator::Equality => Instruction::Eq,
        BinaryOperator::Inequality => Instruction::Neq,
        BinaryOperator::StrictEquality => Instruction::StrictEq,
        BinaryOperator::StrictInequality => Instruction::StrictNeq,
        BinaryOperator::LessThan => Instruction::Lt,
        BinaryOperator::LessEqualThan => Instruction::Lte,
        BinaryOperator::GreaterThan => Instruction::Gt,
        BinaryOperator::GreaterEqualThan => Instruction::Gte,
        BinaryOperator::ShiftLeft => Instruction::Shl,
        BinaryOperator::ShiftRight => Instruction::Sar,
        BinaryOperator::ShiftRightZeroFill => Instruction::Shr,
        BinaryOperator::BitwiseOR => Instruction::BitOr,
        BinaryOperator::BitwiseXOR => Instruction::BitXor,
        BinaryOperator::BitwiseAnd => Instruction::BitAnd,
        BinaryOperator::Instanceof => Instruction::InstanceOf,
        BinaryOperator::In => Instruction::In,
    })
}


/// BoundNames of a formal parameter list: every BindingIdentifier leaf,
/// recursively through object/array patterns, defaults, and the rest
/// element. The count backs the pre-scan's parameter-local reservation
/// (legacy parenthesized_parameter_scan bound_name_count).
fn count_parameter_bound_names(params: &FormalParameters<'_>) -> usize {
    let mut count = 0usize;
    for item in &params.items {
        count_binding_pattern_names(&item.pattern, &mut count);
    }
    if let Some(rest) = &params.rest {
        count_binding_pattern_names(&rest.argument, &mut count);
    }
    count
}

fn count_binding_pattern_names(pattern: &BindingPattern<'_>, count: &mut usize) {
    match &pattern.kind {
        BindingPatternKind::BindingIdentifier(_) => *count += 1,
        BindingPatternKind::ObjectPattern(obj) => {
            for property in &obj.properties {
                count_binding_pattern_names(&property.value, count);
            }
            if let Some(rest) = &obj.rest {
                count_binding_pattern_names(&rest.argument, count);
            }
        }
        BindingPatternKind::ArrayPattern(arr) => {
            for element in arr.elements.iter().flatten() {
                count_binding_pattern_names(element, count);
            }
            if let Some(rest) = &arr.rest {
                count_binding_pattern_names(&rest.argument, count);
            }
        }
        BindingPatternKind::AssignmentPattern(assignment) => {
            count_binding_pattern_names(&assignment.left, count);
        }
    }
}
