//! Independent OXC input for Tachyon.
//!
//! JavaScript keeps its exact source bytes when it enters quickjs-oxide's
//! existing Stack IR builder. This is required for source-text observability
//! and exact QuickJS diagnostics. TypeScript and JSX are transformed to plain
//! JavaScript first. No second statement/expression IR is introduced.

mod metadata;

use oxc::allocator::Allocator;
use oxc::codegen::{Codegen, CodegenOptions, CommentOptions};
use oxc::parser::{ParseOptions, Parser};
use oxc::semantic::SemanticBuilder;
use oxc::span::{GetSpan, SourceType};
use oxc::transformer::{JsxOptions, JsxRuntime, TransformOptions, Transformer, TypeScriptOptions};
use std::path::Path;

pub use metadata::{BindingMetadata, NodeId, NodeMetadata, SourceSpan, TachyonMetadata};
pub use oxc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceKind {
    JavaScript,
    TypeScript,
    Jsx,
    Tsx,
}

impl SourceKind {
    #[must_use]
    pub fn from_filename(filename: &str) -> Self {
        let path = filename.split(['?', '#']).next().unwrap_or(filename);
        match path.rsplit('.').next().unwrap_or_default() {
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "jsx" => Self::Jsx,
            _ => Self::JavaScript,
        }
    }

    fn source_type(self, module: bool) -> SourceType {
        let kind = match self {
            Self::JavaScript if module => SourceType::mjs(),
            Self::JavaScript => SourceType::cjs(),
            Self::TypeScript if module => SourceType::ts().with_module(true),
            Self::TypeScript => SourceType::ts().with_script(true),
            Self::Jsx => SourceType::jsx(),
            Self::Tsx => SourceType::tsx(),
        };
        if matches!(self, Self::Jsx | Self::Tsx) && module {
            kind.with_module(true)
        } else {
            kind
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseGoal {
    Script,
    Module,
    Eval,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub filename: String,
    pub message: String,
    pub span: Option<SourceSpan>,
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}:{}:{}: {}",
            self.filename, self.line, self.column, self.message
        )
    }
}

impl std::error::Error for Diagnostic {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoweredSource {
    /// Exact input for JS, transformed plain JS for TS/JSX/TSX.
    pub code: String,
    pub metadata: TachyonMetadata,
    pub transformed: bool,
}

/// Borrow the transformed OXC AST while its allocator and Semantic results are alive.
/// The engine uses this boundary to emit Stack IR directly from OXC nodes.
/// QuickJS's lexer only treats ASCII CR/LF as line terminators inside block
/// comments, whereas ECMAScript/OXC also treats U+2028 and U+2029 as line
/// terminators there. Replacing U+2028/U+2029 inside /* ... */ with three
/// ASCII spaces preserves exact UTF-8 byte offsets.
fn sanitize_block_comment_unicode_ls_ps(source: &str) -> Option<String> {
    if !source.contains('\u{2028}') && !source.contains('\u{2029}') {
        return None;
    }
    let bytes = source.as_bytes();
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0usize;
    let mut in_block = false;
    let mut in_line = false;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        if in_block {
            if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_block = false;
                i += 2;
                continue;
            }
            if i + 2 < bytes.len()
                && bytes[i] == 0xE2
                && bytes[i + 1] == 0x80
                && (bytes[i + 2] == 0xA8 || bytes[i + 2] == 0xA9)
            {
                let buf = out.get_or_insert_with(|| bytes.to_vec());
                buf[i] = b' ';
                buf[i + 1] = b' ';
                buf[i + 2] = b' ';
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        if in_line {
            if bytes[i] == b'\n' || bytes[i] == b'\r' {
                in_line = false;
            }
            i += 1;
            continue;
        }
        if quote != 0 {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            in_block = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            in_line = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'\'' || bytes[i] == b'"' || bytes[i] == 0x60 {
            quote = bytes[i];
        }
        i += 1;
    }
    out.map(|buf| String::from_utf8(buf).expect("valid utf8"))
}

pub fn with_ast<T>(
    filename: &str,
    source: &str,
    kind: SourceKind,
    goal: ParseGoal,
    visitor: impl FnOnce(&oxc::ast::ast::Program<'_>, TachyonMetadata) -> T,
) -> Result<T, Diagnostic> {
    let sanitized = sanitize_block_comment_unicode_ls_ps(source);
    let parse_source = sanitized.as_deref().unwrap_or(source);
    let allocator = Allocator::default();
    let mut parsed = Parser::new(
        &allocator,
        parse_source,
        kind.source_type(goal == ParseGoal::Module),
    )
    .with_options(ParseOptions {
        parse_regular_expression: false,
        allow_return_outside_function: goal != ParseGoal::Module,
        ..ParseOptions::default()
    })
    .parse();
    if parsed.panicked {
        let panic_offset = parsed
            .errors
            .first()
            .and_then(|error| error.labels.as_ref())
            .and_then(|labels| labels.first())
            .map_or(usize::MAX, |label| label.offset());
        // QuickJS's token parser reports a module-level function
        // redefinition at the second declaration's parameter list, before
        // any later syntax error can hide it.
        if goal == ParseGoal::Module {
            if let Some(diagnostic) =
                module_function_redefinition(filename, source, panic_offset)
            {
                return Err(diagnostic);
            }
        }
        // A with-clause "Unexpected token" loses the whole program to the
        // panic; the attribute position is recovered from the source text.
        if parsed
            .errors
            .first()
            .is_some_and(|error| error.message.as_ref() == "Unexpected token")
        {
            if let Some(diagnostic) = remap_panic_with_clause(filename, source, panic_offset) {
                return Err(diagnostic);
            }
        }
        let mut tolerated = false;
        if let Some(first) = parsed.errors.first() {
            if let Some(outcome) =
                remap_panic_async_contextual_arrow(filename, source, panic_offset, first)
            {
                match outcome {
                    PanicArrow::Tolerate => {
                        parsed
                            .errors
                            .retain(|error| error.message.as_ref() != "Unexpected token");
                        tolerated = true;
                    }
                    PanicArrow::Diagnostic(diagnostic) => return Err(diagnostic),
                }
            }
        }
        if !tolerated {
            return Err(parsed.errors.first().map_or(
                Diagnostic {
                    filename: filename.to_owned(),
                    message: "the OXC parser gave up without a diagnostic".to_owned(),
                    span: None,
                    line: 1,
                    column: 1,
                },
                |error| remap_expected_paren(filename, source, error),
            ));
        }
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program).semantic;
    // OXC recovered from these errors: match QuickJS early-error behavior by
    // tolerating the one form QuickJS accepts (a yield-named generator
    // function expression inside a sloppy generator) and by rewording the
    // errors QuickJS words differently.
    for error in &parsed.errors {
        if let Some(error) = classify_oxc_error(
            filename,
            source,
            semantic.nodes(),
            goal == ParseGoal::Module,
            error,
        ) {
            return Err(error);
        }
    }
    let mut metadata = collect_metadata(&program, &semantic);
    if kind != SourceKind::JavaScript {
        metadata.transformed = true;
        let scoping = semantic.into_scoping();
        let options = TransformOptions {
            jsx: JsxOptions {
                runtime: JsxRuntime::Classic,
                development: false,
                pragma: Some("h".to_owned()),
                pragma_frag: Some("Fragment".to_owned()),
                ..JsxOptions::default()
            },
            typescript: TypeScriptOptions {
                only_remove_type_imports: true,
                ..TypeScriptOptions::default()
            },
            ..TransformOptions::default()
        };
        let transformed = Transformer::new(&allocator, Path::new(filename), &options)
            .build_with_scoping(scoping, &mut program);
        if let Some(error) = transformed.errors.first() {
            return Err(diagnostic(filename, source, error));
        }
    }
    Ok(visitor(&program, metadata))
}

/// Parse, build Semantic information and produce input for the existing Stack IR builder.
///
/// OXC diagnostics remain owned values with no allocator lifetime. The engine's
/// compatibility adapter may choose to let its QuickJS-compatible parser issue
/// the final JS diagnostic, but standalone users receive the OXC diagnostic here.
pub fn lower(
    filename: &str,
    source: &str,
    kind: SourceKind,
    goal: ParseGoal,
) -> Result<LoweredSource, Diagnostic> {
    let allocator = Allocator::default();
    let parsed = Parser::new(
        &allocator,
        source,
        kind.source_type(goal == ParseGoal::Module),
    )
    .with_options(ParseOptions {
        parse_regular_expression: false,
        allow_return_outside_function: goal != ParseGoal::Module,
        ..ParseOptions::default()
    })
    .parse();
    if let Some(error) = parsed.errors.first() {
        return Err(diagnostic(filename, source, error));
    }
    if parsed.panicked {
        return Err(Diagnostic {
            filename: filename.to_owned(),
            message: "the OXC parser gave up without a diagnostic".to_owned(),
            span: None,
            line: 1,
            column: 1,
        });
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program).semantic;
    let mut metadata = collect_metadata(&program, &semantic);
    metadata
        .validate(source.len())
        .map_err(|message| Diagnostic {
            filename: filename.to_owned(),
            message,
            span: None,
            line: 1,
            column: 1,
        })?;

    if kind == SourceKind::JavaScript {
        return Ok(LoweredSource {
            code: source.to_owned(),
            metadata,
            transformed: false,
        });
    }

    metadata.transformed = true;
    let scoping = semantic.into_scoping();
    let options = TransformOptions {
        jsx: JsxOptions {
            runtime: JsxRuntime::Classic,
            development: false,
            pragma: Some("h".to_owned()),
            pragma_frag: Some("Fragment".to_owned()),
            ..JsxOptions::default()
        },
        typescript: TypeScriptOptions {
            only_remove_type_imports: true,
            ..TypeScriptOptions::default()
        },
        ..TransformOptions::default()
    };
    let transformed = Transformer::new(&allocator, Path::new(filename), &options)
        .build_with_scoping(scoping, &mut program);
    if let Some(error) = transformed.errors.first() {
        return Err(diagnostic(filename, source, error));
    }
    let code = Codegen::new()
        .with_options(CodegenOptions {
            single_quote: false,
            minify: false,
            comments: CommentOptions::disabled(),
            source_map_path: None,
            indent_char: oxc::codegen::IndentChar::Space,
            indent_width: 2,
            initial_indent: 0,
        })
        .build(&program)
        .code;
    Ok(LoweredSource {
        code,
        metadata,
        transformed: true,
    })
}

fn unescape_js_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'u' {
            if i + 2 < bytes.len() && bytes[i + 2] == b'{' {
                if let Some(close) = raw[i + 3..].find('}') {
                    if let Ok(cp) = u32::from_str_radix(&raw[i + 3..i + 3 + close], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                            i += 4 + close;
                            continue;
                        }
                    }
                }
            } else if i + 6 <= bytes.len() {
                if let Ok(cp) = u32::from_str_radix(&raw[i + 2..i + 6], 16) {
                    if let Some(ch) = char::from_u32(cp) {
                        out.push(ch);
                        i += 6;
                        continue;
                    }
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn diagnostic(filename: &str, source: &str, error: &oxc::diagnostics::OxcDiagnostic) -> Diagnostic {
    let span = error
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map(|label| SourceSpan {
            start: label.offset() as u32,
            end: (label.offset() + label.len()) as u32,
        });
    let (line, column) = position(source, span.map_or(0, |span| span.start as usize));
    Diagnostic {
        filename: filename.to_owned(),
        message: error.message.to_string(),
        span,
        line,
        column,
    }
}

fn position(source: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(source.len());
    let (mut line, mut column) = (1, 1);
    for (at, character) in source.char_indices() {
        if at >= offset {
            break;
        }
        if character == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

/// Decide the disposition of one recovered OXC parse error.
///
/// None means the error is tolerated on the recovered AST because QuickJS
/// accepts that form. Some means the error surfaces, with the message QuickJS
/// uses for it where that differs from OXC.
fn classify_oxc_error(
    filename: &str,
    source: &str,
    nodes: &oxc::semantic::AstNodes<'_>,
    module: bool,
    error: &oxc::diagnostics::OxcDiagnostic,
) -> Option<Diagnostic> {
    let message = error.message.as_ref();
    if message == "Cannot use `yield` as an identifier in a generator context" {
        return classify_yield_identifier(filename, source, nodes, module, error);
    }
    if message == "Cannot use `await` as an identifier in an async context" {
        return classify_await_identifier(filename, source, nodes, module, error);
    }
    if message == "Unexpected exponentiation expression" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message =
            "unparenthesized unary expression can't appear on the left-hand side of '**'"
                .to_owned();
        return Some(diagnostic);
    }
    if message == "Expected `(` but found `Identifier`" {
        return Some(remap_expected_paren(filename, source, error));
    }
    // Module early errors OXC recovers from, reworded to QuickJS's
    // diagnostics so the compiler's pinned messages survive the frontend
    // switch.
    if let Some(message) = message.strip_prefix("Duplicated export ") {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = format!("duplicate exported name {message}");
        return Some(diagnostic);
    }
    if message == "Duplicated default export" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "duplicate exported name 'default'".to_owned();
        return Some(diagnostic);
    }
    if message == "An export name cannot include a unicode lone surrogate" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "contains unpaired surrogate".to_owned();
        return Some(diagnostic);
    }
    if message == "Keywords cannot contain escape characters" {
        let mut diagnostic = diagnostic(filename, source, error);
        let decoded = diagnostic
            .span
            .and_then(|span| source.get(span.start as usize..span.end as usize))
            .map(unescape_js_ident)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "await".to_owned());
        if decoded == "target" {
            diagnostic.message = "expecting target".to_owned();
        } else {
            diagnostic.message = format!("'{decoded}' is a reserved identifier");
        }
        return Some(diagnostic);
    }
    if message == "Bad escape sequence in untagged template literal" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "malformed escape sequence in string literal".to_owned();
        return Some(diagnostic);
    }
    if message == "Expected a semicolon or an implicit semicolon after a statement, but found none" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "expecting ';'".to_owned();
        return Some(diagnostic);
    }
    if message == "await can only be used in conjunction with `for...of` statements" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "'for await' loop should be used with 'of'".to_owned();
        return Some(diagnostic);
    }
    if message == "The left-hand side of a `for...of` statement may not be `async`" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "'for of' expression cannot start with 'async'".to_owned();
        return Some(diagnostic);
    }
    if let Some(remapped) = remap_common_oxc_message(filename, source, error) {
        return Some(remapped);
    }    if message == "Constructor can't be an async method" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "invalid method name".to_owned();
        return Some(diagnostic);
    }    if message == "Classes may not have a static property named 'prototype'" {
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = "invalid method name".to_owned();
        return Some(diagnostic);
    }
    if message.ends_with("has already been declared") {
        if let Some(diagnostic) = remap_duplicate_attribute_key(filename, source, nodes, error) {
            return Some(diagnostic);
        }
    }
    if message == "Unexpected token" {
        if let Some(diagnostic) = remap_attribute_token(filename, source, nodes, error) {
            return Some(diagnostic);
        }
        let mut diagnostic = diagnostic(filename, source, error);
        if let Some(token) = unexpected_token_text(source, &diagnostic) {
            diagnostic.message = format!("unexpected token in expression: '{token}'");
        }
        return Some(diagnostic);
    }
    Some(diagnostic(filename, source, error))
}

/// QuickJS accepts a generator function expression named `yield` exactly when
/// the nearest enclosing function is a sloppy generator (unescaped). OXC
/// rejects that single form but recovers with the identifier in place, so it
/// is tolerated here. Every other position of the same OXC error gets the
/// QuickJS message: the reserved-identifier error at a function name
/// position, the expression-token error elsewhere.
fn classify_yield_identifier(
    filename: &str,
    source: &str,
    nodes: &oxc::semantic::AstNodes<'_>,
    module: bool,
    error: &oxc::diagnostics::OxcDiagnostic,
) -> Option<Diagnostic> {
    let span = error
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map(|label| oxc::span::Span::new(label.offset() as u32, (label.offset() + label.len()) as u32))
        .unwrap_or_default();
    let escaped = source
        .get(span.start as usize..)
        .is_some_and(|text| text.starts_with('\\'));
    // The function whose declared name sits at the error span, if any.
    let named = nodes.iter().find_map(|node| {
        if let oxc::ast::ast_kind::AstKind::Function(function) = node.kind() {
            if function.id.as_ref().is_some_and(|id| id.span == span) {
                return Some(node.id());
            }
        }
        None
    });
    if let Some(node_id) = named {
        let tolerated = !escaped && {
            let (generator, strict) = enclosing_function_context(nodes, node_id, module);
            function_parent_is_expression(nodes, node_id) && generator && !strict
        };
        if tolerated {
            return None;
        }
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = if function_parent_is_expression(nodes, node_id) {
            "'yield' is a reserved identifier".to_owned()
        } else {
            "function name expected".to_owned()
        };
        return Some(diagnostic);
    }
    if let Some((arrow_node_id, async_offset)) =
        single_async_arrow_parameter(nodes, source, span)
    {
        let (_, yield_kw) = quickjs_lexical_keywords(
            nodes,
            module,
            None,
            oxc::span::Span::new(async_offset as u32, (async_offset + 1) as u32),
            Some(arrow_node_id),
        );
        if !yield_kw {
            return None;
        }
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = async_contextual_probe_failure_message(source, async_offset).to_owned();
        return Some(diagnostic);
    }
    let error_node = nodes
        .iter()
        .find(|node| node.span() == span)
        .map(|node| node.id());
    let (_, yield_kw) = quickjs_lexical_keywords(nodes, module, error_node, span, None);
    if !yield_kw {
        return None;
    }
    let mut diagnostic = diagnostic(filename, source, error);
    diagnostic.message = if formal_parameter_slot(nodes, span) {
        if escaped {
            "'yield' is a reserved identifier".to_owned()
        } else {
            "missing formal parameter".to_owned()
        }
    } else {
        "unexpected token in expression: 'yield'".to_owned()
    };
    Some(diagnostic)
}

fn classify_await_identifier(
    filename: &str,
    source: &str,
    nodes: &oxc::semantic::AstNodes<'_>,
    module: bool,
    error: &oxc::diagnostics::OxcDiagnostic,
) -> Option<Diagnostic> {
    use oxc::ast::ast_kind::AstKind;
    let span = error
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map(|label| {
            oxc::span::Span::new(label.offset() as u32, (label.offset() + label.len()) as u32)
        })
        .unwrap_or_default();
    let escaped = source
        .get(span.start as usize..)
        .is_some_and(|text| text.starts_with('\\'));
    let named = nodes.iter().find_map(|node| {
        if let AstKind::Function(function) = node.kind() {
            if function.id.as_ref().is_some_and(|id| id.span == span) {
                return Some(node.id());
            }
        }
        None
    });
    if let Some(node_id) = named {
        if function_parent_is_expression(nodes, node_id) {
            if !escaped && enclosing_function_async(nodes, node_id) {
                return None;
            }
            let mut diagnostic = diagnostic(filename, source, error);
            diagnostic.message = "'await' is a reserved identifier".to_owned();
            return Some(diagnostic);
        }
        return Some(diagnostic(filename, source, error));
    }
    if let Some((arrow_node_id, async_offset)) =
        single_async_arrow_parameter(nodes, source, span)
    {
        let (await_kw, _) = quickjs_lexical_keywords(
            nodes,
            module,
            None,
            oxc::span::Span::new(async_offset as u32, (async_offset + 1) as u32),
            Some(arrow_node_id),
        );
        if !await_kw {
            return None;
        }
        let mut diagnostic = diagnostic(filename, source, error);
        diagnostic.message = async_contextual_probe_failure_message(source, async_offset).to_owned();
        return Some(diagnostic);
    }
    let error_node = nodes
        .iter()
        .find(|node| node.span() == span)
        .map(|node| node.id());
    let (await_kw, _) = quickjs_lexical_keywords(nodes, module, error_node, span, None);
    if !await_kw {
        return None;
    }
    let mut diagnostic = diagnostic(filename, source, error);
    if formal_parameter_slot(nodes, span) {
        diagnostic.message = if escaped {
            "'await' is a reserved identifier".to_owned()
        } else {
            "missing formal parameter".to_owned()
        };
    }
    Some(diagnostic)
}

fn enclosing_function_async(
    nodes: &oxc::semantic::AstNodes<'_>,
    node_id: oxc::syntax::node::NodeId,
) -> bool {
    use oxc::ast::ast_kind::AstKind;
    for ancestor in nodes.ancestors(node_id) {
        if ancestor.id() == node_id {
            continue;
        }
        match ancestor.kind() {
            AstKind::Function(function) => return function.r#async,
            AstKind::ArrowFunctionExpression(arrow) => return arrow.r#async,
            AstKind::StaticBlock(_) => return true,
            _ => {}
        }
    }
    false
}

/// QuickJS token-timing model: `await` and `yield` are keywords only in the
/// lexical context in effect at the token. Returns `(await_is_keyword, yield_is_keyword)`.
fn quickjs_lexical_keywords(
    nodes: &oxc::semantic::AstNodes<'_>,
    module: bool,
    error_node: Option<oxc::syntax::node::NodeId>,
    span: oxc::span::Span,
    exclude_node: Option<oxc::syntax::node::NodeId>,
) -> (bool, bool) {
    use oxc::ast::ast_kind::AstKind;
    struct FunctionPosition {
        node_id: oxc::syntax::node::NodeId,
        is_arrow: bool,
        own_async: bool,
        own_generator: bool,
        in_parameters: bool,
        length: u32,
    }
    let mut innermost: Option<FunctionPosition> = None;
    for node in nodes.iter() {
        if exclude_node.is_some_and(|id| id == node.id()) {
            continue;
        }
        let candidate = match node.kind() {
            AstKind::Function(function) => {
                let node_span = node.span();
                if node_span.start <= span.start && span.end <= node_span.end {
                    Some(FunctionPosition {
                        node_id: node.id(),
                        is_arrow: false,
                        own_async: function.r#async,
                        own_generator: function.generator,
                        in_parameters: node_span.start <= span.start
                            && span.end <= function.params.span.end,
                        length: node_span.end - node_span.start,
                    })
                } else {
                    None
                }
            }
            AstKind::ArrowFunctionExpression(arrow) => {
                let node_span = node.span();
                if node_span.start <= span.start && span.end <= node_span.end {
                    Some(FunctionPosition {
                        node_id: node.id(),
                        is_arrow: true,
                        own_async: arrow.r#async,
                        own_generator: false,
                        in_parameters: node_span.start <= span.start
                            && span.end <= arrow.params.span.end,
                        length: node_span.end - node_span.start,
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(pos) = candidate {
            if innermost.as_ref().is_none_or(|best| pos.length < best.length) {
                innermost = Some(pos);
            }
        }
    }
    let Some(pos) = innermost else {
        let program_strict = module
            || nodes.iter().any(|node| {
                if let AstKind::Program(program) = node.kind() {
                    program
                        .directives
                        .iter()
                        .any(|directive| directive.directive.as_str() == "use strict")
                } else {
                    false
                }
            });
        return (module, program_strict);
    };
    let mut parent_async = false;
    let mut parent_generator = false;
    let mut parent_static_block = false;
    for ancestor in nodes.ancestors(pos.node_id) {
        if ancestor.id() == pos.node_id {
            continue;
        }
        match ancestor.kind() {
            AstKind::Function(function) => {
                parent_async = function.r#async;
                parent_generator = function.generator;
                break;
            }
            AstKind::ArrowFunctionExpression(arrow) => {
                parent_async = arrow.r#async;
                parent_generator = false;
                break;
            }
            AstKind::StaticBlock(_) => {
                parent_static_block = true;
                break;
            }
            _ => {}
        }
    }
    let (_, strict) = match error_node {
        Some(node_id) => enclosing_function_context(nodes, node_id, module),
        None => enclosing_function_context(nodes, pos.node_id, module),
    };
    let await_kw = module
        || if pos.is_arrow {
            if pos.in_parameters {
                pos.own_async || parent_async || parent_static_block
            } else {
                pos.own_async
            }
        } else {
            pos.own_async
        };
    let yield_kw = strict
        || if pos.is_arrow {
            if pos.in_parameters {
                parent_generator
            } else {
                false
            }
        } else {
            pos.own_generator
        };
    (await_kw, yield_kw)
}

fn single_async_arrow_parameter(
    nodes: &oxc::semantic::AstNodes<'_>,
    source: &str,
    span: oxc::span::Span,
) -> Option<(oxc::syntax::node::NodeId, usize)> {
    use oxc::ast::ast::BindingPatternKind;
    use oxc::ast::ast_kind::AstKind;
    for node in nodes.iter() {
        if let AstKind::ArrowFunctionExpression(arrow) = node.kind() {
            if !arrow.r#async || arrow.params.items.len() != 1 {
                continue;
            }
            let matches = matches!(
                &arrow.params.items[0].pattern.kind,
                BindingPatternKind::BindingIdentifier(identifier) if identifier.span == span
            );
            if !matches {
                continue;
            }
            if source.get(arrow.params.span.start as usize..arrow.params.span.start as usize + 1)
                == Some("(")
            {
                continue;
            }
            let async_offset = arrow.span.start as usize;
            if source.get(async_offset..async_offset + 5) == Some("async") {
                return Some((node.id(), async_offset));
            }
        }
    }
    None
}

fn formal_parameter_slot(
    nodes: &oxc::semantic::AstNodes<'_>,
    span: oxc::span::Span,
) -> bool {
    use oxc::ast::ast_kind::AstKind;
    let Some(error_node) = nodes.iter().find(|node| node.span() == span) else {
        return false;
    };
    for ancestor in nodes.ancestors(error_node.id()) {
        match ancestor.kind() {
            AstKind::FormalParameters(_) => return true,
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => return false,
            _ => {}
        }
    }
    false
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn trim_source_left(source: &str, mut index: usize) -> usize {
    while index > 0
        && matches!(
            source.as_bytes()[index - 1],
            b' ' | b'\t' | b'\r' | b'\n'
        )
    {
        index -= 1;
    }
    index
}

fn trim_source_right(source: &str, mut index: usize) -> usize {
    while index < source.len()
        && matches!(source.as_bytes()[index], b' ' | b'\t' | b'\r' | b'\n')
    {
        index += 1;
    }
    index
}

fn keyword_before(source: &str, index: usize, keyword: &str) -> bool {
    index >= keyword.len()
        && source.get(index - keyword.len()..index) == Some(keyword)
        && (index == keyword.len() || !is_word_byte(source.as_bytes()[index - keyword.len() - 1]))
}

fn parenthesized_default_before(source: &str, index: usize) -> Option<usize> {
    let trimmed = source.get(..index)?.trim_end();
    if !trimmed.ends_with('=') {
        return None;
    }
    let without_equal = trimmed[..trimmed.len() - 1].trim_end();
    let mut ident_start = without_equal.len();
    while ident_start > 0 && is_word_byte(without_equal.as_bytes()[ident_start - 1]) {
        ident_start -= 1;
    }
    if ident_start == without_equal.len() || ident_start == 0 {
        return None;
    }
    let before_ident = without_equal[..ident_start].trim_end();
    if !before_ident.ends_with('(') {
        return None;
    }
    Some(before_ident.len() - 1)
}

fn async_contextual_probe_failure_message(source: &str, async_offset: usize) -> &'static str {
    let before = trim_source_left(source, async_offset);
    if keyword_before(source, before, "return") {
        return "expecting ';'";
    }
    if parenthesized_default_before(source, before).is_some() {
        return "expecting ','";
    }
    "expecting ';'"
}

enum PanicArrow {
    Tolerate,
    Diagnostic(Diagnostic),
}

fn remap_panic_async_contextual_arrow(
    filename: &str,
    source: &str,
    panic_offset: usize,
    first_error: &oxc::diagnostics::OxcDiagnostic,
) -> Option<PanicArrow> {
    let message = first_error.message.as_ref();
    if message == "Unexpected token" && source.get(panic_offset..panic_offset + 2) == Some("=>") {
        let mut index = trim_source_left(source, panic_offset);
        if !keyword_before(source, index, "await") {
            return None;
        }
        index = trim_source_left(source, index - 5);
        if !keyword_before(source, index, "async") {
            return None;
        }
        let async_offset = index - 5;
        let before = trim_source_left(source, async_offset);
        if let Some(open_paren) = parenthesized_default_before(source, before) {
            if parenthesized_default_before(source, open_paren).is_some() {
                return Some(PanicArrow::Tolerate);
            }
            let mut diagnostic = diagnostic(filename, source, first_error);
            diagnostic.message = "expecting ','".to_owned();
            return Some(PanicArrow::Diagnostic(diagnostic));
        }
        if keyword_before(source, before, "return") {
            let mut diagnostic = diagnostic(filename, source, first_error);
            diagnostic.message = "expecting ';'".to_owned();
            return Some(PanicArrow::Diagnostic(diagnostic));
        }
        return None;
    }
    if message.starts_with("Expected a semicolon") {
        let bytes = source.as_bytes();
        let mut search = 0usize;
        while let Some(found) = source[search..].find("async") {
            let async_at = search + found;
            search = async_at + 1;
            if async_at > 0 && is_word_byte(bytes[async_at - 1]) {
                continue;
            }
            let mut cursor = trim_source_right(source, async_at + 5);
            if source.get(cursor..cursor + 1) != Some("(") {
                continue;
            }
            cursor = trim_source_right(source, cursor + 1);
            let ident_start = cursor;
            while cursor < source.len() && is_word_byte(bytes[cursor]) {
                cursor += 1;
            }
            if cursor == ident_start {
                continue;
            }
            cursor = trim_source_right(source, cursor);
            if source.get(cursor..cursor + 1) != Some("=")
                || source.get(cursor + 1..cursor + 2) == Some(">")
            {
                continue;
            }
            cursor = trim_source_right(source, cursor + 1);
            if source.get(cursor..cursor + 5) == Some("await")
                && (cursor + 5 == source.len() || !is_word_byte(bytes[cursor + 5]))
            {
                let (line, column) = position(source, cursor);
                return Some(PanicArrow::Diagnostic(Diagnostic {
                    filename: filename.to_owned(),
                    message: "await in default expression".to_owned(),
                    span: Some(SourceSpan {
                        start: cursor as u32,
                        end: (cursor + 5) as u32,
                    }),
                    line,
                    column,
                }));
            }
        }
    }
    None
}

/// Whether a Function node sits in an expression position. QuickJS's
/// token-sensitive escape hatch for a `yield` name applies only to function
/// expressions; a declaration in the same spelling reports a missing name.
fn function_parent_is_expression(
    nodes: &oxc::semantic::AstNodes<'_>,
    node_id: oxc::syntax::node::NodeId,
) -> bool {
    use oxc::ast::ast_kind::AstKind;
    !matches!(
        nodes.parent_kind(node_id),
        AstKind::Program(_)
            | AstKind::FunctionBody(_)
            | AstKind::BlockStatement(_)
            | AstKind::SwitchCase(_)
            | AstKind::StaticBlock(_)
            | AstKind::IfStatement(_)
            | AstKind::LabeledStatement(_)
            | AstKind::WhileStatement(_)
            | AstKind::DoWhileStatement(_)
            | AstKind::ForStatement(_)
            | AstKind::ForInStatement(_)
            | AstKind::ForOfStatement(_)
            | AstKind::WithStatement(_)
    )
}

/// The nearest function enclosing a node: whether it is a generator, and
/// whether the code inside it is strict. Strictness is inherited from any
/// ancestor function's prologue, any enclosing class, or a strict program.
fn enclosing_function_context(
    nodes: &oxc::semantic::AstNodes<'_>,
    node_id: oxc::syntax::node::NodeId,
    module: bool,
) -> (bool, bool) {
    let mut generator: Option<bool> = None;
    let mut strict = module;
    for ancestor in nodes.ancestors(node_id) {
        match ancestor.kind() {
            oxc::ast::ast_kind::AstKind::Function(function) => {
                if generator.is_none() {
                    generator = Some(function.generator);
                }
                if function_strict(function) {
                    strict = true;
                }
            }
            oxc::ast::ast_kind::AstKind::ArrowFunctionExpression(_) => {
                if generator.is_none() {
                    generator = Some(false);
                }
            }
            oxc::ast::ast_kind::AstKind::Class(_)
            | oxc::ast::ast_kind::AstKind::ClassBody(_) => {
                strict = true;
            }
            oxc::ast::ast_kind::AstKind::Program(program) => {
                if program
                    .directives
                    .iter()
                    .any(|directive| directive.directive.as_str() == "use strict")
                {
                    strict = true;
                }
            }
            _ => {}
        }
    }
    (generator.unwrap_or(false), strict)
}

fn function_strict(function: &oxc::ast::ast::Function<'_>) -> bool {
    function.body.as_ref().is_some_and(|body| {
        body
            .directives
            .iter()
            .any(|directive| directive.directive.as_str() == "use strict")
    })
}


/// The source token at a diagnostic's span start: an identifier-shaped word
/// or one punctuation/character. Used to reword OXC's generic "Unexpected
/// token" into QuickJS's token-specific expression diagnostic.
fn unexpected_token_text(source: &str, diagnostic: &Diagnostic) -> Option<String> {
    let span = diagnostic.span?;
    let rest = source.get(span.start as usize..)?;
    let mut token = String::new();
    for character in rest.chars() {
        if character.is_ascii_alphanumeric() || character == '_' || character == '$' {
            token.push(character);
        } else {
            break;
        }
    }
    if token.is_empty() {
        if rest.starts_with("=>") {
            Some("=>".to_owned())
        } else {
            rest.chars().next().map(|character| character.to_string())
        }
    } else {
        Some(token)
    }
}

/// Reword a recovered duplicate-binding error whose span sits inside an
/// import/export attribute list: QuickJS reports the duplicate key against
/// the attribute's value literal.
fn remap_duplicate_attribute_key(
    filename: &str,
    source: &str,
    nodes: &oxc::semantic::AstNodes<'_>,
    error: &oxc::diagnostics::OxcDiagnostic,
) -> Option<Diagnostic> {
    use oxc::ast::ast_kind::AstKind;
    fn decoded_key(key: &oxc::ast::ast::ImportAttributeKey<'_>) -> String {
        match key {
            oxc::ast::ast::ImportAttributeKey::Identifier(identifier) => {
                identifier.name.as_str().to_owned()
            }
            oxc::ast::ast::ImportAttributeKey::StringLiteral(literal) => {
                literal.value.to_string()
            }
        }
    }
    let offset = error
        .labels
        .as_ref()?
        .first()?
        .offset() as u32;
    let attributes: Vec<&oxc::ast::ast::ImportAttribute<'_>> = nodes
        .iter()
        .filter_map(|node| {
            if let AstKind::ImportAttribute(attribute) = node.kind() {
                Some(attribute)
            } else {
                None
            }
        })
        .collect();
    let original = attributes
        .iter()
        .find(|attribute| attribute.span.start <= offset && offset < attribute.span.end)?;
    let value_span = attributes
        .iter()
        .filter(|attribute| attribute.span.start > original.span.start)
        .find(|attribute| decoded_key(&attribute.key) == decoded_key(&original.key))
        .map_or(original.value.span, |attribute| attribute.value.span);
    let mut diagnostic = diagnostic(filename, source, error);
    diagnostic.message = "duplicate with key".to_owned();
    diagnostic.span = Some(SourceSpan {
        start: value_span.start,
        end: value_span.end,
    });
    let (line, column) = position(source, value_span.start as usize);
    diagnostic.line = line;
    diagnostic.column = column;
    Some(diagnostic)
}
/// Reword a recovered "Unexpected token" whose span sits inside an import
/// attribute: a bad key reports "identifier expected" at the token, a bad
/// value reports "string expected" at the attribute's key.
fn remap_attribute_token(
    filename: &str,
    source: &str,
    nodes: &oxc::semantic::AstNodes<'_>,
    error: &oxc::diagnostics::OxcDiagnostic,
) -> Option<Diagnostic> {
    use oxc::ast::ast_kind::AstKind;
    let offset = error
        .labels
        .as_ref()?
        .first()?
        .offset() as u32;
    let (attribute_span, key_span) = nodes.iter().find_map(|node| {
        if let AstKind::ImportAttribute(attribute) = node.kind() {
            let span = attribute.span;
            (span.start <= offset && offset < span.end)
                .then_some((attribute.span, attribute.key.span()))
        } else {
            None
        }
    })?;
    let mut diagnostic = diagnostic(filename, source, error);
    if offset < key_span.end {
        diagnostic.message = "identifier expected".to_owned();
    } else {
        diagnostic.message = "string expected".to_owned();
        diagnostic.span = Some(SourceSpan {
            start: attribute_span.start,
            end: attribute_span.end,
        });
        let (line, column) = position(source, attribute_span.start as usize);
        diagnostic.line = line;
        diagnostic.column = column;
    }
    Some(diagnostic)
}



/// Source-level fallback for a panicked "Unexpected token" inside a
/// `with { ... }` import attribute clause: OXC abandons the program there, so
/// the attribute position is recovered by scanning the clause text. A bad
/// key reports "identifier expected" at the token; a bad value reports
/// "string expected" at the entry's key.
fn remap_panic_with_clause(
    filename: &str,
    source: &str,
    offset: usize,
) -> Option<Diagnostic> {
    let bytes = source.as_bytes();
    fn skip_terminated(
        bytes: &[u8],
        mut index: usize,
        quote: u8,
    ) -> usize {
        index += 1;
        while index < bytes.len() && bytes[index] != quote {
            if bytes[index] == b'\\' {
                index += 1;
            }
            index += 1;
        }
        (index + 1).min(bytes.len())
    }
    // Collect with-clause brace ranges: `with` as a standalone word, then
    // the first `{`, then its balanced match.
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'"' | b'\'' => {
                index = skip_terminated(bytes, index, byte);
                continue;
            }
            b'`' => {
                index = skip_terminated(bytes, index, b'`');
                continue;
            }
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'/' => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'*' => {
                index += 2;
                while index + 1 < bytes.len()
                    && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
                continue;
            }
            _ => {}
        }
        if byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_' || bytes[index] == b'$')
            {
                index += 1;
            }
            if &source[start..index] == "with" {
                let mut cursor = index;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor < bytes.len() && bytes[cursor] == b'{' {
                    let clause_start = cursor;
                    let mut depth = 1usize;
                    cursor += 1;
                    while cursor < bytes.len() && depth > 0 {
                        match bytes[cursor] {
                            b'"' | b'\'' => {
                                cursor = skip_terminated(bytes, cursor, bytes[cursor]);
                                continue;
                            }
                            b'`' => {
                                cursor = skip_terminated(bytes, cursor, b'`');
                                continue;
                            }
                            b'{' => depth += 1,
                            b'}' => depth -= 1,
                            _ => {}
                        }
                        cursor += 1;
                    }
                    if clause_start <= offset && offset < cursor {
                        return remap_with_clause_entry(
                            filename,
                            source,
                            clause_start,
                            cursor.min(bytes.len()),
                            offset,
                        );
                    }
                }
            }
            continue;
        }
        index += 1;
    }
    None
}

/// One entry of a with-clause: `key: value`. The offset's position relative
/// to the entry's top-level colon decides which QuickJS diagnostic applies.
fn remap_with_clause_entry(
    filename: &str,
    source: &str,
    clause_start: usize,
    clause_end: usize,
    offset: usize,
) -> Option<Diagnostic> {
    let bytes = source.as_bytes();
    let mut entry_start = clause_start + 1;
    while entry_start < clause_end && bytes[entry_start].is_ascii_whitespace() {
        entry_start += 1;
    }
    let mut entry_end = clause_end.saturating_sub(1);
    while entry_end > entry_start && bytes[entry_end - 1].is_ascii_whitespace() {
        entry_end -= 1;
    }
    // Walk the entries, tracking the current one and its top-level colon.
    let mut index = entry_start;
    let mut current_start = entry_start;
    let mut current_colon: Option<usize> = None;
    let mut depth = 0usize;
    while index <= entry_end {
        if index == entry_end {
            return classify_with_clause_entry(
                filename,
                source,
                current_start,
                current_colon,
                offset,
            );
        }
        match bytes[index] {
            b'"' | b'\'' => {
                let mut cursor = index + 1;
                while cursor < bytes.len() && bytes[cursor] != bytes[index] {
                    if bytes[cursor] == b'\\' {
                        cursor += 1;
                    }
                    cursor += 1;
                }
                index = (cursor + 1).min(bytes.len());
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b':' if depth == 0 => {
                if current_colon.is_none() {
                    current_colon = Some(index);
                }
            }
            b',' if depth == 0 => {
                let mut next_start = index + 1;
                while next_start < bytes.len() && bytes[next_start].is_ascii_whitespace() {
                    next_start += 1;
                }
                if offset <= index {
                    return classify_with_clause_entry(
                        filename,
                        source,
                        current_start,
                        current_colon,
                        offset,
                    );
                }
                current_start = next_start;
                current_colon = None;
            }
            _ => {}
        }
        index += 1;
    }
    classify_with_clause_entry(
        filename,
        source,
        current_start,
        current_colon,
        offset,
    )
}

fn classify_with_clause_entry(
    filename: &str,
    source: &str,
    entry_start: usize,
    colon: Option<usize>,
    offset: usize,
) -> Option<Diagnostic> {
    let (line, column) = position(source, offset);
    let mut diagnostic = Diagnostic {
        filename: filename.to_owned(),
        message: String::new(),
        span: Some(SourceSpan {
            start: offset as u32,
            end: (offset + 1) as u32,
        }),
        line,
        column,
    };
    match colon {
        Some(colon) if offset > colon => {
            diagnostic.message = "string expected".to_owned();
            diagnostic.span = Some(SourceSpan {
                start: entry_start as u32,
                end: (entry_start + 1) as u32,
            });
            let (line, column) = position(source, entry_start);
            diagnostic.line = line;
            diagnostic.column = column;
        }
        _ => {
            diagnostic.message = "identifier expected".to_owned();
        }
    }
    Some(diagnostic)
}

/// Scan module source for a repeated top-level function declaration whose
/// second parameter list begins at or before `stop_offset`. QuickJS reports
/// this redefinition while reading the second declaration's header, so it
/// precedes any later syntax error. The span points at the `(`, matching the
/// token parser's diagnostic position.
fn module_function_redefinition(
    filename: &str,
    source: &str,
    stop_offset: usize,
) -> Option<Diagnostic> {
    fn is_word(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
    }
    fn skip_word(bytes: &[u8], mut index: usize) -> usize {
        while index < bytes.len() && is_word(bytes[index]) {
            index += 1;
        }
        index
    }
    let bytes = source.as_bytes();
    let mut seen: Vec<(String, usize)> = Vec::new();
    let mut index = 0usize;
    let mut depth = 0usize;
    let mut statement_start = true;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b' ' | b'\t' | b'\r' | b'\n' => {
                index += 1;
                continue;
            }
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'/' => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'*' => {
                index += 2;
                while index + 1 < bytes.len()
                    && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
                continue;
            }
            b'"' | b'\'' => {
                let quote = byte;
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
                index += 1;
                statement_start = false;
                continue;
            }
            b'`' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'`' {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
                index += 1;
                statement_start = false;
                continue;
            }
            b'(' | b'[' => {
                depth += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
            }
            b'{' => {
                if depth == 0 {
                    statement_start = true;
                    index += 1;
                    continue;
                }
                depth += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    statement_start = true;
                    index += 1;
                    continue;
                }
            }
            _ => {}
        }
        if depth > 0 || !statement_start || !is_word(byte) {
            if byte == b';' && depth == 0 {
                statement_start = true;
            } else {
                statement_start = false;
            }
            index = if is_word(byte) {
                skip_word(bytes, index)
            } else {
                index + 1
            };
            continue;
        }
        // At a statement start: `function` or `async` possibly beginning a
        // top-level function declaration.
        let word_end = skip_word(bytes, index);
        let word = &source[index..word_end];
        let mut next = word_end;
        if word == "async" {
            let mut peek = next;
            while peek < bytes.len() && bytes[peek].is_ascii_whitespace() {
                peek += 1;
            }
            let peek_end = skip_word(bytes, peek);
            if peek >= bytes.len() || &source[peek..peek_end] != "function" {
                statement_start = false;
                index = next;
                continue;
            }
            next = peek_end;
            skip_star(&mut next, bytes);
        } else if word != "function" {
            statement_start = false;
            index = next;
            continue;
        } else {
            skip_star(&mut next, bytes);
        }
        // Read the declared name after optional whitespace and comments.
        let mut cursor = next;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b' ' | b'\t' | b'\r' | b'\n' => cursor += 1,
                b'/' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'/' => {
                    cursor += 2;
                    while cursor < bytes.len() && bytes[cursor] != b'\n' {
                        cursor += 1;
                    }
                }
                b'/' if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'*' => {
                    cursor += 2;
                    while cursor + 1 < bytes.len()
                        && !(bytes[cursor] == b'*' && bytes[cursor + 1] == b'/')
                    {
                        cursor += 1;
                    }
                    cursor = (cursor + 2).min(bytes.len());
                }
                _ => break,
            }
        }
        let name_end = skip_word(bytes, cursor);
        if name_end == cursor {
            // Anonymous function expression used as a statement.
            index = cursor;
            statement_start = false;
            continue;
        }
        let name = source[cursor..name_end].to_owned();
        let mut paren = name_end;
        while paren < bytes.len() && bytes[paren].is_ascii_whitespace() {
            paren += 1;
        }
        // Without a parameter list (truncated source) QuickJS still reported
        // the redefinition while reading the declaration header, so the
        // report position falls back to the end of the name.
        let has_paren = paren < bytes.len() && bytes[paren] == b'(';
        if !has_paren {
            paren = name_end;
        }
        if seen.iter().any(|(seen_name, _)| *seen_name == name) {
            if paren <= stop_offset {
                let span = SourceSpan {
                    start: paren as u32,
                    end: (paren + 1) as u32,
                };
                let (line, column) = position(source, paren);
                return Some(Diagnostic {
                    filename: filename.to_owned(),
                    message: "invalid redefinition of global identifier in module code"
                        .to_owned(),
                    span: Some(span),
                    line,
                    column,
                });
            }
        } else {
            seen.push((name, paren));
        }
        statement_start = false;
        index = paren;
    }
    None
}

fn skip_star(index: &mut usize, bytes: &[u8]) {
    let mut cursor = *index;
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    if cursor < bytes.len() && bytes[cursor] == b'*' {
        *index = cursor + 1;
    }
}

/// `*async` followed by another identifier names a generator method `async`
/// and then a property name QuickJS rejects as its own early error.
fn remap_expected_paren(
    filename: &str,
    source: &str,
    error: &oxc::diagnostics::OxcDiagnostic,
) -> Diagnostic {
    let start = error
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map_or(0, |label| label.offset());
    let before = source.get(..start).unwrap_or("");
    let trimmed = before.trim_end();
    let generator_async_name = trimmed
        .strip_suffix("async")
        .is_some_and(|head| head.trim_end().ends_with('*'));
    let mut diagnostic = diagnostic(filename, source, error);
    if generator_async_name {
        diagnostic.message = "invalid property name".to_owned();
        return diagnostic;
    }
    if let Some(remapped) = remap_common_oxc_message(filename, source, error) {
        return remapped;
    }
    if error.message.as_ref() == "Unexpected token" {
        if trimmed.ends_with("import")
            && !trimmed[..trimmed.len() - "import".len()]
                .ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        {
            diagnostic.message = "expecting '('".to_owned();
        } else if let Some(token) = unexpected_token_text(source, &diagnostic) {
            diagnostic.message = format!("unexpected token in expression: '{token}'");
        }
    } else if error.message.as_ref() == "Keywords cannot contain escape characters" {
        let decoded = diagnostic
            .span
            .and_then(|span| source.get(span.start as usize..span.end as usize))
            .map(unescape_js_ident)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "await".to_owned());
        if decoded == "target" {
            diagnostic.message = "expecting target".to_owned();
        } else {
            diagnostic.message = format!("'{decoded}' is a reserved identifier");
        }
    }
    diagnostic
}

fn remap_common_oxc_message(
    filename: &str,
    source: &str,
    error: &oxc::diagnostics::OxcDiagnostic,
) -> Option<Diagnostic> {
    let message = error.message.as_ref();
    if message == "Expected a semicolon or an implicit semicolon after a statement, but found none" {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "expecting ';'".to_owned();
        return Some(diag);
    }
    if message == "Missing initializer in const declaration" {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "missing initializer for const variable".to_owned();
        return Some(diag);
    }
    if message == "Lexical declaration cannot appear in a single-statement context" {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "lexical declarations can't appear in single-statement context".to_owned();
        return Some(diag);
    }
    if message == "Expected switch clause" {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "invalid switch statement".to_owned();
        return Some(diag);
    }
    if message == "A `default` clause cannot appear more than once in a `switch` statement"
        || message == "Multiple default clauses"
    {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "duplicate default".to_owned();
        return Some(diag);
    }
    if message.starts_with("Expected `:` but found ") {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "expecting ':'".to_owned();
        return Some(diag);
    }
    if message.starts_with("Expected `,` or `]` but found ") {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "expecting ']'".to_owned();
        return Some(diag);
    }
    if message == "Cannot assign to this expression" {
        let mut diag = diagnostic(filename, source, error);
        if let Some(span) = diag.span {
            let before = source
                .get(..span.start as usize)
                .unwrap_or("")
                .trim_end()
                .trim_end_matches('(')
                .trim_end();
            let after = source
                .get(span.end as usize..)
                .unwrap_or("")
                .trim_start()
                .trim_start_matches(')')
                .trim_start();
            if before.ends_with("++")
                || before.ends_with("--")
                || after.starts_with("++")
                || after.starts_with("--")
            {
                diag.message = "invalid increment/decrement operand".to_owned();
                return Some(diag);
            }
            if (before.ends_with("for(") || before.ends_with("for (") || before.contains("for(") || before.contains("for ("))
                && (after.starts_with("in ") || after.starts_with("in(") || after.starts_with("in[") || after.starts_with("in{") || after.starts_with("of ") || after.starts_with("of(") || after.starts_with("of[") || after.starts_with("of{"))
            {
                diag.message = "invalid for in/of left hand-side".to_owned();
                return Some(diag);
            }
            diag.message = "invalid assignment left-hand side".to_owned();
            return Some(diag);
        }
    }
    if message.starts_with("Identifier expected. ")
        && message.ends_with(" is a reserved word that cannot be used here.")
    {
        let mut diag = diagnostic(filename, source, error);
        if let Some(span) = diag.span {
            let raw = source.get(span.start as usize..span.end as usize).unwrap_or("");
            if raw.contains('\\') {
                let decoded = unescape_js_ident(raw);
                if !decoded.is_empty() {
                    diag.message = format!("'{decoded}' is a reserved identifier");
                    return Some(diag);
                }
            }
            let before = source.get(..span.start as usize).unwrap_or("").trim_end();
            if before.ends_with("var") || before.ends_with("const") {
                diag.message = "variable name expected".to_owned();
                return Some(diag);
            }
            if before.ends_with("let") {
                diag.message = "expecting ';'".to_owned();
                return Some(diag);
            }
        }
    }
    if message == "Assigning to `eval` in strict mode"
        || message == "Assigning to `arguments` in strict mode"
    {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "invalid lvalue in strict mode".to_owned();
        return Some(diag);
    }
    if message.contains("accessor must")
        || message.contains("accessor cannot have")
        || message == "A 'get' accessor must not have any formal parameters."
        || message == "A 'set' accessor must have exactly one formal parameter."
    {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "invalid number of arguments for getter or setter".to_owned();
        return Some(diag);
    }
    if message == "Redeclaration of __proto__ property" || message.contains("Duplicate __proto__") {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "duplicate __proto__ property name".to_owned();
        return Some(diag);
    }
    if message == "Unterminated string" {
        let mut diag = diagnostic(filename, source, error);
        diag.message = "unexpected end of string".to_owned();
        return Some(diag);
    }
    None
}

fn collect_metadata(
    _program: &oxc::ast::ast::Program<'_>,
    semantic: &oxc::semantic::Semantic<'_>,
) -> TachyonMetadata {
    let nodes = semantic
        .nodes()
        .iter()
        .map(|node| {
            let span = node.span();
            NodeMetadata {
                id: NodeId(node.id().index() as u32),
                kind: ast_kind_name(node.kind()),
                span: SourceSpan {
                    start: span.start,
                    end: span.end,
                },
                scope_id: Some(node.scope_id().index() as u32),
            }
        })
        .collect();
    let scoping = semantic.scoping();
    let bindings = scoping
        .symbol_ids()
        .map(|symbol| BindingMetadata {
            symbol_id: symbol.index() as u32,
            name: scoping.symbol_name(symbol).to_owned(),
            span: {
                let span = scoping.symbol_span(symbol);
                SourceSpan {
                    start: span.start,
                    end: span.end,
                }
            },
            scope_id: scoping.symbol_scope_id(symbol).index() as u32,
            declaration_node_id: scoping.symbol_declaration(symbol).index() as u32,
            mutated: scoping.symbol_is_mutated(symbol),
        })
        .collect();
    TachyonMetadata {
        nodes,
        bindings,
        instruction_nodes: Vec::new(),
        transformed: false,
    }
}

// Keep the sidecar independent of Debug formatting and OXC versions.
fn ast_kind_name(kind: oxc::ast::ast_kind::AstKind<'_>) -> &'static str {
    use oxc::ast::ast_kind::AstKind;
    match kind {
        AstKind::Program(_) => "Program",
        AstKind::IdentifierReference(_) => "IdentifierReference",
        AstKind::BindingIdentifier(_) => "BindingIdentifier",
        AstKind::Function(_) => "Function",
        AstKind::ArrowFunctionExpression(_) => "ArrowFunctionExpression",
        AstKind::VariableDeclaration(_) => "VariableDeclaration",
        AstKind::VariableDeclarator(_) => "VariableDeclarator",
        AstKind::ExpressionStatement(_) => "ExpressionStatement",
        AstKind::BlockStatement(_) => "BlockStatement",
        AstKind::ReturnStatement(_) => "ReturnStatement",
        AstKind::IfStatement(_) => "IfStatement",
        AstKind::CallExpression(_) => "CallExpression",
        AstKind::NumericLiteral(_) => "NumericLiteral",
        AstKind::StringLiteral(_) => "StringLiteral",
        AstKind::BooleanLiteral(_) => "BooleanLiteral",
        AstKind::NullLiteral(_) => "NullLiteral",
        AstKind::BigIntLiteral(_) => "BigIntLiteral",
        AstKind::RegExpLiteral(_) => "RegExpLiteral",
        AstKind::TemplateLiteral(_) => "TemplateLiteral",
        AstKind::BinaryExpression(_) => "BinaryExpression",
        AstKind::LogicalExpression(_) => "LogicalExpression",
        AstKind::UnaryExpression(_) => "UnaryExpression",
        AstKind::AssignmentExpression(_) => "AssignmentExpression",
        AstKind::ObjectExpression(_) => "ObjectExpression",
        AstKind::ArrayExpression(_) => "ArrayExpression",
        AstKind::Class(_) => "Class",
        AstKind::ImportDeclaration(_) => "ImportDeclaration",
        AstKind::ExportNamedDeclaration(_) => "ExportNamedDeclaration",
        AstKind::ExportDefaultDeclaration(_) => "ExportDefaultDeclaration",
        AstKind::ExportAllDeclaration(_) => "ExportAllDeclaration",
        _ => "Other",
    }
}

/// wasm32 smoke entry: it exercises Parser, Semantic, metadata and TS lowering.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tachyon_frontend_wasm_probe() -> u32 {
    lower(
        "probe.ts",
        "const answer: number = 40 + 2;",
        SourceKind::TypeScript,
        ParseGoal::Script,
    )
    .map_or(0, |output| output.metadata.nodes.len() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_preserves_exact_source_and_collects_bindings() {
        let source = "function f( x ){const y=x+1;return y}\n";
        let output = lower(
            "fixture.js",
            source,
            SourceKind::JavaScript,
            ParseGoal::Script,
        )
        .unwrap();
        assert_eq!(output.code, source);
        assert!(!output.transformed);
        assert!(
            output
                .metadata
                .bindings
                .iter()
                .any(|binding| binding.name == "f")
        );
        assert!(
            output
                .metadata
                .bindings
                .iter()
                .any(|binding| binding.name == "y")
        );
        output.metadata.validate(source.len()).unwrap();
    }

    #[test]
    fn typescript_erases_types_but_keeps_runtime_values() {
        let output = lower(
            "fixture.ts",
            "interface Gone { x: number }\nexport const n: number = 42;",
            SourceKind::TypeScript,
            ParseGoal::Module,
        )
        .unwrap();
        assert!(output.transformed);
        assert!(!output.code.contains("interface"));
        assert!(!output.code.contains(": number"));
        assert!(output.code.contains("42"));
    }

    #[test]
    fn jsx_and_tsx_use_the_explicit_classic_runtime() {
        for (filename, kind) in [("x.jsx", SourceKind::Jsx), ("x.tsx", SourceKind::Tsx)] {
            let source = if kind == SourceKind::Tsx {
                "const x: any = <div id=\"a\">text</div>;"
            } else {
                "const x = <div id=\"a\">text</div>;"
            };
            let output = lower(filename, source, kind, ParseGoal::Script).unwrap();
            assert!(output.code.contains("h("), "{}", output.code);
            assert!(!output.code.contains("<div"));
        }
    }

    #[test]
    fn diagnostics_have_stable_one_based_positions() {
        let error = lower(
            "bad.js",
            "const x = 1;\nlet = ;",
            SourceKind::JavaScript,
            ParseGoal::Script,
        )
        .unwrap_err();
        assert_eq!(error.filename, "bad.js");
        assert_eq!(error.line, 2);
        assert!(error.column >= 1);
        assert!(error.span.is_some());
    }

}
