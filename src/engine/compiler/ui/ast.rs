//! Typed Perceus-UI module AST, full TypeScript model-type representation, and
//! View Description trees built directly over the engine's [`Parser`] and [`Lexer`].
#![allow(dead_code, clippy::large_enum_variant, clippy::result_large_err)]

use crate::engine::compiler::lexer::{
    Keyword, LexContext, Lexer, LexerOptions, LexicalGoal, Position, Punctuator, Span,
    TemplatePartKind, Token, TokenKind,
};
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::literals::parse_number;
use crate::engine::compiler::resolution::resolve_identifiers;
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiSpan};
use crate::engine::compiler::ui::jsx::{
    is_tsx_filename, normalize_jsx_text, scan_jsx_string_attr, scan_raw_jsx_text,
};
use crate::engine::value::{JsString, PrimitiveValue};
use crate::source::SourceText;

#[derive(Clone, Debug)]
pub struct UiModuleAst {
    pub filename: String,
    pub source: String,
    pub is_tsx: bool,
    pub is_host: bool,
    pub imports: Vec<UiImportDecl>,
    pub exports: Vec<UiReExportDecl>,
    pub local_exports: Vec<(String, String, Span)>,
    pub decls: Vec<UiTopDecl>,
}

#[derive(Clone, Debug)]
pub struct UiImportDecl {
    pub specifier: String,
    pub is_type_only: bool,
    pub default_binding: Option<(String, Span)>,
    pub namespace_binding: Option<(String, Span)>,
    pub named: Vec<UiImportItem>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiImportItem {
    pub imported: String,
    pub local: String,
    pub is_type: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiReExportDecl {
    pub specifier: String,
    pub is_type_only: bool,
    pub items: Option<Vec<(String, String, Span)>>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarDeclKind {
    Const,
    Let,
    Var,
}

#[derive(Clone, Debug)]
pub enum UiTopDecl {
    Interface(UiInterfaceDecl),
    TypeAlias(UiTypeAliasDecl),
    ConstEnum(UiConstEnumDecl),
    RuntimeEnum {
        name: String,
        exported: bool,
        span: Span,
    },
    ClassDecl {
        name: String,
        exported: bool,
        span: Span,
    },
    Var(UiTopVarDecl),
    Fn(UiFnDecl),
    DefaultExport {
        expr: UiExpr,
        span: Span,
    },
    Stmt(UiStmt),
}

#[derive(Clone, Debug)]
pub struct UiInterfaceDecl {
    pub name: String,
    pub type_params: Vec<String>,
    pub extends: Vec<UiType>,
    pub obj: UiObjectType,
    pub exported: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiTypeAliasDecl {
    pub name: String,
    pub type_params: Vec<String>,
    pub ty: UiType,
    pub exported: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum ConstEnumValue {
    Int(i32),
    Float(f64),
    Str(String),
}

#[derive(Clone, Debug)]
pub struct UiConstEnumDecl {
    pub name: String,
    pub members: Vec<(String, ConstEnumValue)>,
    pub exported: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiTopVarDecl {
    pub kind: VarDeclKind,
    pub bindings: Vec<UiLocalBinding>,
    pub exported: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum UiBindingPattern {
    Ident(String, Span),
    Object(Vec<UiObjectPatternProp>, Span),
    Array(Vec<Option<UiBindingPattern>>, Span),
}

#[derive(Clone, Debug)]
pub struct UiObjectPatternProp {
    pub key: String,
    pub target: UiBindingPattern,
    pub default: Option<UiExpr>,
    pub is_rest: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiLocalBinding {
    pub pattern: UiBindingPattern,
    pub ty: Option<UiType>,
    pub init: Option<UiExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiParam {
    pub pattern: UiBindingPattern,
    pub ty: Option<UiType>,
    pub optional: bool,
    pub is_rest: bool,
    pub default: Option<UiExpr>,
    pub span: Span,
}

impl UiParam {
    #[must_use]
    pub fn ident_name(&self) -> Option<&str> {
        match &self.pattern {
            UiBindingPattern::Ident(n, _) => Some(n.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct UiFnDecl {
    pub name: String,
    pub type_params: Vec<String>,
    pub params: Vec<UiParam>,
    pub ret_ty: Option<UiType>,
    pub is_async: bool,
    pub is_generator: bool,
    pub body: Vec<UiStmt>,
    pub exported: bool,
    pub is_default_export: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiFieldDecl {
    pub name: String,
    pub ty: UiType,
    pub optional: bool,
    pub optional_span: Option<Span>,
    pub readonly: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct UiObjectType {
    pub fields: Vec<UiFieldDecl>,
    pub index_signature: Option<Span>,
    pub mapped_type: Option<Span>,
    pub method_signature: Option<Span>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum UiType {
    Number(Span),
    Boolean(Span),
    String(Span),
    Null(Span),
    Undefined(Span),
    Void(Span),
    Never(Span),
    Any(Span),
    Unknown(Span),
    StringLit(String, Span),
    NumberLit(f64, Span),
    BoolLit(bool, Span),
    Array(Box<UiType>, Span),
    Tuple(Vec<UiType>, Span),
    Union(Vec<UiType>, Span),
    Intersection(Vec<UiType>, Span),
    Object(UiObjectType),
    Ref {
        name: String,
        type_args: Vec<UiType>,
        span: Span,
    },
    Function {
        params: Vec<(String, UiType)>,
        ret: Box<UiType>,
        span: Span,
    },
}

impl UiType {
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Number(s)
            | Self::Boolean(s)
            | Self::String(s)
            | Self::Null(s)
            | Self::Undefined(s)
            | Self::Void(s)
            | Self::Never(s)
            | Self::Any(s)
            | Self::Unknown(s)
            | Self::StringLit(_, s)
            | Self::NumberLit(_, s)
            | Self::BoolLit(_, s)
            | Self::Array(_, s)
            | Self::Tuple(_, s)
            | Self::Union(_, s)
            | Self::Intersection(_, s) => *s,
            Self::Object(o) => o.span,
            Self::Ref { span, .. } | Self::Function { span, .. } => *span,
        }
    }
}

#[derive(Clone, Debug)]
pub enum UiStmt {
    Block(Vec<UiStmt>, Span),
    Var {
        kind: VarDeclKind,
        decls: Vec<UiLocalBinding>,
        span: Span,
    },
    Expr(UiExpr, Span),
    Return(Option<UiExpr>, Span),
    If {
        cond: UiExpr,
        then_branch: Box<UiStmt>,
        else_branch: Option<Box<UiStmt>>,
        span: Span,
    },
    Switch {
        disc: UiExpr,
        cases: Vec<UiSwitchCase>,
        span: Span,
    },
    For {
        init: Option<Box<UiForInit>>,
        cond: Option<UiExpr>,
        update: Option<UiExpr>,
        body: Box<UiStmt>,
        span: Span,
    },
    ForOf {
        kind: VarDeclKind,
        binding: UiBindingPattern,
        iterable: UiExpr,
        body: Box<UiStmt>,
        span: Span,
    },
    ForIn {
        binding: String,
        object: UiExpr,
        body: Box<UiStmt>,
        span: Span,
    },
    While {
        cond: UiExpr,
        body: Box<UiStmt>,
        span: Span,
    },
    DoWhile {
        body: Box<UiStmt>,
        cond: UiExpr,
        span: Span,
    },
    Try {
        try_block: Vec<UiStmt>,
        catch_param: Option<String>,
        catch_block: Option<Vec<UiStmt>>,
        finally_block: Option<Vec<UiStmt>>,
        span: Span,
    },
    Break(Option<String>, Span),
    Continue(Option<String>, Span),
    Throw(UiExpr, Span),
    Fn(Box<UiFnDecl>),
    Empty(Span),
}

impl UiStmt {
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Block(_, s)
            | Self::Var { span: s, .. }
            | Self::Expr(_, s)
            | Self::Return(_, s)
            | Self::If { span: s, .. }
            | Self::Switch { span: s, .. }
            | Self::For { span: s, .. }
            | Self::ForOf { span: s, .. }
            | Self::ForIn { span: s, .. }
            | Self::While { span: s, .. }
            | Self::DoWhile { span: s, .. }
            | Self::Try { span: s, .. }
            | Self::Break(_, s)
            | Self::Continue(_, s)
            | Self::Throw(_, s)
            | Self::Empty(s) => *s,
            Self::Fn(f) => f.span,
        }
    }
}

#[derive(Clone, Debug)]
pub enum UiForInit {
    Var {
        kind: VarDeclKind,
        decls: Vec<UiLocalBinding>,
        span: Span,
    },
    Expr(UiExpr),
}

#[derive(Clone, Debug)]
pub struct UiSwitchCase {
    pub test: Option<UiExpr>,
    pub stmts: Vec<UiStmt>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Minus,
    Not,
    BitNot,
    Typeof,
    Void,
    Delete,
    Await,
}

impl UnaryOp {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plus => "+",
            Self::Minus => "-",
            Self::Not => "!",
            Self::BitNot => "~",
            Self::Typeof => "typeof ",
            Self::Void => "void ",
            Self::Delete => "delete ",
            Self::Await => "await ",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateOp {
    Inc,
    Dec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Exp,
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
    Lt,
    Lte,
    Gt,
    Gte,
    Shl,
    Shr,
    UShr,
    BitAnd,
    BitOr,
    BitXor,
    And,
    Or,
    Nullish,
    In,
    Instanceof,
}

impl BinaryOp {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Rem => "%",
            Self::Exp => "**",
            Self::Eq => "==",
            Self::Neq => "!=",
            Self::StrictEq => "===",
            Self::StrictNeq => "!==",
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Shl => "<<",
            Self::Shr => ">>",
            Self::UShr => ">>>",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::BitXor => "^",
            Self::And => "&&",
            Self::Or => "||",
            Self::Nullish => "??",
            Self::In => "in",
            Self::Instanceof => "instanceof",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Exp,
    Shl,
    Shr,
    UShr,
    BitAnd,
    BitOr,
    BitXor,
    And,
    Or,
    Nullish,
}

impl AssignOp {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assign => "=",
            Self::Add => "+=",
            Self::Sub => "-=",
            Self::Mul => "*=",
            Self::Div => "/=",
            Self::Rem => "%=",
            Self::Exp => "**=",
            Self::Shl => "<<=",
            Self::Shr => ">>=",
            Self::UShr => ">>>=",
            Self::BitAnd => "&=",
            Self::BitOr => "|=",
            Self::BitXor => "^=",
            Self::And => "&&=",
            Self::Or => "||=",
            Self::Nullish => "??=",
        }
    }

    #[must_use]
    pub const fn to_binary(self) -> Option<BinaryOp> {
        Some(match self {
            Self::Assign => return None,
            Self::Add => BinaryOp::Add,
            Self::Sub => BinaryOp::Sub,
            Self::Mul => BinaryOp::Mul,
            Self::Div => BinaryOp::Div,
            Self::Rem => BinaryOp::Rem,
            Self::Exp => BinaryOp::Exp,
            Self::Shl => BinaryOp::Shl,
            Self::Shr => BinaryOp::Shr,
            Self::UShr => BinaryOp::UShr,
            Self::BitAnd => BinaryOp::BitAnd,
            Self::BitOr => BinaryOp::BitOr,
            Self::BitXor => BinaryOp::BitXor,
            Self::And => BinaryOp::And,
            Self::Or => BinaryOp::Or,
            Self::Nullish => BinaryOp::Nullish,
        })
    }
}

#[derive(Clone, Debug)]
pub enum UiArrayElem {
    Expr(UiExpr),
    Spread(UiExpr, Span),
    Hole,
}

#[derive(Clone, Debug)]
pub enum UiObjProp {
    KeyVal {
        key: String,
        key_span: Span,
        value: UiExpr,
        shorthand: bool,
        span: Span,
    },
    Spread {
        expr: UiExpr,
        span: Span,
    },
    Method {
        name: String,
        params: Vec<UiParam>,
        body: Vec<UiStmt>,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub enum UiCallArg {
    Expr(UiExpr),
    Spread(UiExpr, Span),
}

#[derive(Clone, Debug)]
pub enum UiArrowBody {
    Expr(Box<UiExpr>),
    Block(Vec<UiStmt>),
}

#[derive(Clone, Debug)]
pub struct UiJsxNode {
    pub tag: Option<String>,
    pub type_args: Vec<UiType>,
    pub attrs: Vec<UiJsxAttr>,
    pub children: Vec<UiJsxChild>,
    pub self_closing: bool,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum UiJsxAttr {
    Named {
        name: String,
        name_span: Span,
        value: UiJsxAttrValue,
        span: Span,
    },
    Spread {
        expr: UiExpr,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub enum UiJsxAttrValue {
    BoolShorthand,
    String(String, Span),
    Expr(UiExpr, Span),
    Jsx(Box<UiJsxNode>),
}

#[derive(Clone, Debug)]
pub enum UiJsxChild {
    Text(String, Span),
    Element(Box<UiJsxNode>),
    Expr {
        is_spread: bool,
        expr: UiExpr,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub enum UiExpr {
    Null(Span),
    Undefined(Span),
    This(Span),
    Bool(bool, Span),
    Number(f64, String, Span),
    String(String, Span),
    RegExp {
        pattern: String,
        flags: String,
        span: Span,
    },
    Template {
        head: String,
        parts: Vec<(UiExpr, String)>,
        span: Span,
    },
    Ident(String, Span),
    Array(Vec<UiArrayElem>, Span),
    Object(Vec<UiObjProp>, Span),
    Member {
        object: Box<UiExpr>,
        prop: String,
        optional: bool,
        span: Span,
    },
    Index {
        object: Box<UiExpr>,
        index: Box<UiExpr>,
        optional: bool,
        span: Span,
    },
    Call {
        callee: Box<UiExpr>,
        type_args: Vec<UiType>,
        args: Vec<UiCallArg>,
        optional: bool,
        span: Span,
    },
    New {
        callee: Box<UiExpr>,
        type_args: Vec<UiType>,
        args: Vec<UiCallArg>,
        span: Span,
    },
    Unary {
        op: UnaryOp,
        expr: Box<UiExpr>,
        span: Span,
    },
    Update {
        op: UpdateOp,
        prefix: bool,
        expr: Box<UiExpr>,
        span: Span,
    },
    Binary {
        op: BinaryOp,
        left: Box<UiExpr>,
        right: Box<UiExpr>,
        span: Span,
    },
    Assign {
        op: AssignOp,
        target: Box<UiExpr>,
        value: Box<UiExpr>,
        span: Span,
    },
    Cond {
        cond: Box<UiExpr>,
        then_expr: Box<UiExpr>,
        else_expr: Box<UiExpr>,
        span: Span,
    },
    Arrow {
        is_async: bool,
        type_params: Vec<String>,
        params: Vec<UiParam>,
        ret_ty: Option<UiType>,
        body: UiArrowBody,
        span: Span,
    },
    FnExpr {
        name: Option<String>,
        is_async: bool,
        is_generator: bool,
        params: Vec<UiParam>,
        ret_ty: Option<UiType>,
        body: Vec<UiStmt>,
        span: Span,
    },
    TypeAs {
        expr: Box<UiExpr>,
        is_const: bool,
        ty: Option<UiType>,
        span: Span,
    },
    NonNull(Box<UiExpr>, Span),
    DynamicImport {
        arg: Box<UiExpr>,
        span: Span,
    },
    Paren(Box<UiExpr>, Span),
    Seq(Vec<UiExpr>, Span),
    Jsx(Box<UiJsxNode>),
}

impl UiExpr {
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Null(s)
            | Self::Undefined(s)
            | Self::This(s)
            | Self::Bool(_, s)
            | Self::Number(_, _, s)
            | Self::String(_, s)
            | Self::RegExp { span: s, .. }
            | Self::Template { span: s, .. }
            | Self::Ident(_, s)
            | Self::Array(_, s)
            | Self::Object(_, s)
            | Self::Member { span: s, .. }
            | Self::Index { span: s, .. }
            | Self::Call { span: s, .. }
            | Self::New { span: s, .. }
            | Self::Unary { span: s, .. }
            | Self::Update { span: s, .. }
            | Self::Binary { span: s, .. }
            | Self::Assign { span: s, .. }
            | Self::Cond { span: s, .. }
            | Self::Arrow { span: s, .. }
            | Self::FnExpr { span: s, .. }
            | Self::TypeAs { span: s, .. }
            | Self::NonNull(_, s)
            | Self::DynamicImport { span: s, .. }
            | Self::Paren(_, s)
            | Self::Seq(_, s) => *s,
            Self::Jsx(j) => j.span,
        }
    }

    #[must_use]
    pub fn peel_parens(&self) -> &Self {
        let mut cur = self;
        loop {
            match cur {
                Self::Paren(inner, _) | Self::NonNull(inner, _) => cur = inner,
                Self::TypeAs {
                    expr,
                    is_const: false,
                    ..
                } => cur = expr,
                _ => return cur,
            }
        }
    }
}

/// Parse and resolve one `.ts`, `.tsx`, or `.host.ts` module using the engine's
/// front-end [`Parser`] + `resolve_identifiers` and build its typed [`UiModuleAst`].
pub fn parse_ui_module(
    filename: &str,
    source: &str,
    is_host: bool,
) -> Result<UiModuleAst, UiDiagnostic> {
    let is_tsx = is_tsx_filename(filename);
    // 1. Validate with the engine's own single-pass TS/TSX Parser + lexical identifier resolver!
    let source_text = SourceText::from_utf8(source);
    let js_name = JsString::try_from_utf8(filename).map_err(|e| {
        UiDiagnostic::error(
            "SYNTAX",
            UiSpan::point(filename, 1, 1),
            e.to_string(),
            "Check module filename encoding.",
        )
    })?;
    let mut tree = Parser::parse_module_source_with_ts(&source_text, js_name, true)
        .map_err(|err| front_error_to_diag(filename, source, &err))?;
    resolve_identifiers(&mut tree).map_err(|err| front_error_to_diag(filename, source, &err))?;
    if let Some(err) = tree.pending_unsupported.take() {
        return Err(front_error_to_diag(filename, source, &err));
    }

    // 2. Build the full typed UI AST over the engine's own `Lexer`.
    let mut reader = AstReader::new(filename, source, is_tsx, is_host)?;
    reader.parse_module()
}

fn front_error_to_diag(
    filename: &str,
    source: &str,
    error: &crate::engine::api::error::Error,
) -> UiDiagnostic {
    let span = match error.span() {
        Some(sp) => UiSpan::from_bytes(
            filename,
            source,
            sp.start.byte_offset,
            sp.end.byte_offset.max(sp.start.byte_offset + 1),
        ),
        None => UiSpan::point(filename, 1, 1),
    };
    let msg = error.message();
    let msg_lower = msg.to_ascii_lowercase();
    if msg_lower.contains("stack overflow")
        || msg_lower.contains("too deep")
        || msg_lower.contains("recursion limit")
        || msg_lower.contains("register limit")
        || msg_lower.contains("constant pool")
    {
        return UiDiagnostic::error(
            "PUI802",
            span,
            format!("Expression or function exceeds engine compilation limits ({msg})."),
            "Split the deeply nested expression or oversized function into smaller pure helpers or sub-transactions.",
        );
    }
    UiDiagnostic::error(
        "SYNTAX",
        span,
        msg.to_owned(),
        "Fix the syntax error in the TypeScript/TSX source.",
    )
}

struct AstReader<'a> {
    filename: &'a str,
    source: &'a str,
    is_tsx: bool,
    is_host: bool,
    lexer: Lexer<'a>,
    token: Token<'a>,
    prev_end: Position,
    allow_in: bool,
}

impl<'a> AstReader<'a> {
    fn new(
        filename: &'a str,
        source: &'a str,
        is_tsx: bool,
        is_host: bool,
    ) -> Result<Self, UiDiagnostic> {
        let mut lexer = Lexer::with_options(
            source,
            LexerOptions {
                context: LexContext {
                    strict: true,
                    module: true,
                    generator: false,
                    async_function: false,
                },
                allow_html_comments: false,
            },
        );
        let first = lexer
            .next_token()
            .map_err(|e| Self::lex_diag(filename, source, e.span))?;
        Ok(Self {
            filename,
            source,
            is_tsx,
            is_host,
            lexer,
            token: first,
            prev_end: Position::new(0, 1, 1),
            allow_in: true,
        })
    }

    fn lex_diag(filename: &str, source: &str, span: Span) -> UiDiagnostic {
        UiDiagnostic::error(
            "SYNTAX",
            UiSpan::from_bytes(
                filename,
                source,
                span.start.byte_offset,
                span.end.byte_offset,
            ),
            "Lexical error in module source.",
            "Check string, template, or token syntax.",
        )
    }

    fn err_here(&self, msg: impl Into<String>) -> UiDiagnostic {
        let sp = self.token.span;
        UiDiagnostic::error(
            "SYNTAX",
            UiSpan::from_bytes(
                self.filename,
                self.source,
                sp.start.byte_offset,
                sp.end.byte_offset.max(sp.start.byte_offset + 1),
            ),
            msg,
            "Fix the TypeScript/TSX syntax.",
        )
    }

    fn advance(&mut self) -> Result<(), UiDiagnostic> {
        self.advance_with_goal(LexicalGoal::Div)
    }

    fn advance_with_goal(&mut self, goal: LexicalGoal) -> Result<(), UiDiagnostic> {
        if !matches!(self.token.kind, TokenKind::Eof) {
            self.prev_end = self.token.span.end;
            self.token = self
                .lexer
                .next_token_with_goal(goal)
                .map_err(|e| Self::lex_diag(self.filename, self.source, e.span))?;
        }
        Ok(())
    }

    fn seek_div(&mut self, pos: Position) -> Result<(), UiDiagnostic> {
        self.prev_end = pos;
        self.lexer.seek(pos);
        self.token = self
            .lexer
            .next_token_with_goal(LexicalGoal::Div)
            .map_err(|e| Self::lex_diag(self.filename, self.source, e.span))?;
        Ok(())
    }

    fn relex_regexp_if_slash(&mut self) -> Result<(), UiDiagnostic> {
        if matches!(
            self.token.kind,
            TokenKind::Punctuator(Punctuator::Divide | Punctuator::DivideAssign)
        ) {
            let line_before = self.token.line_terminator_before;
            self.lexer.seek(self.token.span.start);
            self.token = self
                .lexer
                .next_token_with_goal(LexicalGoal::RegExp)
                .map_err(|e| Self::lex_diag(self.filename, self.source, e.span))?;
            self.token.line_terminator_before = line_before;
        }
        Ok(())
    }

    fn at_eof(&self) -> bool {
        matches!(self.token.kind, TokenKind::Eof)
    }

    fn is_punct(&self, p: Punctuator) -> bool {
        matches!(self.token.kind, TokenKind::Punctuator(cur) if cur == p)
    }

    fn is_kw(&self, kw: Keyword) -> bool {
        matches!(self.token.kind, TokenKind::Keyword(cur) if cur == kw)
    }

    fn is_contextual(&self, word: &str) -> bool {
        match &self.token.kind {
            TokenKind::Identifier(id) => !id.has_escape && id.raw == word,
            TokenKind::Keyword(kw) => kw.as_str() == word,
            _ => false,
        }
    }

    fn consume_punct(&mut self, p: Punctuator) -> Result<bool, UiDiagnostic> {
        if self.is_punct(p) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_punct(&mut self, p: Punctuator) -> Result<Span, UiDiagnostic> {
        let sp = self.token.span;
        if self.consume_punct(p)? {
            Ok(sp)
        } else {
            Err(self.err_here(format!("expected '{}'", p.as_str())))
        }
    }

    fn consume_semi(&mut self) -> Result<(), UiDiagnostic> {
        let _ = self.consume_punct(Punctuator::Semicolon)?;
        Ok(())
    }

    fn peek_next(&self) -> Option<Token<'a>> {
        let mut clone = self.lexer.clone();
        clone.seek(self.token.span.end);
        clone.next_token_with_goal(LexicalGoal::Div).ok()
    }

    fn ident_text(&self, id: &crate::engine::compiler::lexer::Identifier<'a>) -> String {
        let raw = id.raw.strip_prefix('#').unwrap_or(id.raw);
        if !id.has_escape {
            raw.to_owned()
        } else {
            self.lexer.decode_identifier_text(id.raw)
        }
    }

    fn decode_str_token(&self, span: Span) -> Result<String, UiDiagnostic> {
        let body = span.start.byte_offset + 1..span.end.byte_offset - 1;
        if !self.source.as_bytes()[body.clone()].contains(&b'\\') {
            return Ok(self.source[body].to_owned());
        }
        let val = self
            .lexer
            .decode_string_literal(span.start)
            .map_err(|e| Self::lex_diag(self.filename, self.source, e.span))?;
        Ok(String::from_utf16_lossy(&val.utf16))
    }

    fn decode_tpl_part(
        &self,
        part: &crate::engine::compiler::lexer::TemplatePart<'a>,
        span: Span,
    ) -> Result<String, UiDiagnostic> {
        let is_initial = matches!(
            part.kind,
            TemplatePartKind::NoSubstitution | TemplatePartKind::Head
        );
        if part.invalid_escape {
            let raw = self
                .lexer
                .decode_template_raw_value(span.start, is_initial)
                .map_err(|e| Self::lex_diag(self.filename, self.source, e.span))?;
            return Ok(String::from_utf16_lossy(&raw.utf16));
        }
        let cooked = self
            .lexer
            .decode_template_cooked_value(span.start, is_initial)
            .map_err(|e| Self::lex_diag(self.filename, self.source, e.span))?;
        Ok(String::from_utf16_lossy(&cooked.utf16))
    }

    fn expect_ident_or_kw_name(&mut self) -> Result<(String, Span), UiDiagnostic> {
        let sp = self.token.span;
        let name = match &self.token.kind {
            TokenKind::Identifier(id) => self.ident_text(id),
            TokenKind::Keyword(kw) => kw.as_str().to_owned(),
            _ => return Err(self.err_here("expected identifier")),
        };
        self.advance()?;
        Ok((name, sp))
    }

    fn expect_ident_name(&mut self) -> Result<(String, Span), UiDiagnostic> {
        let sp = self.token.span;
        let name = match &self.token.kind {
            TokenKind::Identifier(id) => self.ident_text(id),
            // Contextual keywords allowed as bindings in strict TS (`type`, `from`, `as`, `of`, `async`, `get`, `set`)
            TokenKind::Keyword(Keyword::Yield | Keyword::Await) => {
                return Err(self.err_here("reserved identifier"));
            }
            _ => return Err(self.err_here("expected identifier")),
        };
        self.advance()?;
        Ok((name, sp))
    }

    fn parse_module(&mut self) -> Result<UiModuleAst, UiDiagnostic> {
        let mut imports = Vec::new();
        let mut exports = Vec::new();
        let mut local_exports = Vec::new();
        let mut decls = Vec::new();

        while !self.at_eof() {
            if self.consume_punct(Punctuator::Semicolon)? {
                continue;
            }
            if self.is_kw(Keyword::Import) && self.static_import_ahead() {
                imports.push(self.parse_import_decl()?);
                continue;
            }
            if self.is_kw(Keyword::Export) {
                self.parse_export_item(&mut exports, &mut local_exports, &mut decls)?;
                continue;
            }
            if let Some(top) = self.try_parse_top_decl(false)? {
                decls.push(top);
                continue;
            }
            let stmt = self.parse_stmt()?;
            decls.push(UiTopDecl::Stmt(stmt));
        }

        Ok(UiModuleAst {
            filename: self.filename.to_owned(),
            source: self.source.to_owned(),
            is_tsx: self.is_tsx,
            is_host: self.is_host,
            imports,
            exports,
            local_exports,
            decls,
        })
    }

    fn static_import_ahead(&self) -> bool {
        let Some(next) = self.peek_next() else {
            return false;
        };
        !matches!(
            next.kind,
            TokenKind::Punctuator(Punctuator::LeftParen | Punctuator::Dot)
        )
    }

    fn parse_import_decl(&mut self) -> Result<UiImportDecl, UiDiagnostic> {
        let start = self.token.span.start;
        self.advance()?; // `import`

        // Side-effect import `import "./foo";`
        if matches!(self.token.kind, TokenKind::String(_)) {
            let sp = self.token.span;
            let specifier = self.decode_str_token(sp)?;
            self.advance()?;
            self.skip_import_attributes()?;
            self.consume_semi()?;
            return Ok(UiImportDecl {
                specifier,
                is_type_only: false,
                default_binding: None,
                namespace_binding: None,
                named: Vec::new(),
                span: Span::new(start, self.prev_end),
            });
        }

        let mut is_type_only = false;
        if self.is_contextual("type")
            && let Some(next) = self.peek_next()
            && !matches!(next.kind, TokenKind::Identifier(id) if id.raw == "from")
            && !matches!(next.kind, TokenKind::Punctuator(Punctuator::Comma))
        {
            is_type_only = true;
            self.advance()?;
        }

        let mut default_binding = None;
        let mut namespace_binding = None;
        let mut named = Vec::new();

        if let TokenKind::Identifier(_) = &self.token.kind {
            let (def_name, def_sp) = self.expect_ident_name()?;
            default_binding = Some((def_name, def_sp));
            if self.consume_punct(Punctuator::Comma)? {
                self.parse_import_clause_rest(&mut namespace_binding, &mut named)?;
            }
        } else {
            self.parse_import_clause_rest(&mut namespace_binding, &mut named)?;
        }

        if !self.is_contextual("from") {
            return Err(self.err_here("expected 'from' in import declaration"));
        }
        self.advance()?;
        let sp = self.token.span;
        if !matches!(self.token.kind, TokenKind::String(_)) {
            return Err(self.err_here("expected module specifier string"));
        }
        let specifier = self.decode_str_token(sp)?;
        self.advance()?;
        self.skip_import_attributes()?;
        self.consume_semi()?;

        Ok(UiImportDecl {
            specifier,
            is_type_only,
            default_binding,
            namespace_binding,
            named,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_import_clause_rest(
        &mut self,
        namespace_binding: &mut Option<(String, Span)>,
        named: &mut Vec<UiImportItem>,
    ) -> Result<(), UiDiagnostic> {
        if self.consume_punct(Punctuator::Multiply)? {
            if !self.is_contextual("as") {
                return Err(self.err_here("expected 'as' after '*'"));
            }
            self.advance()?;
            let (ns, sp) = self.expect_ident_name()?;
            *namespace_binding = Some((ns, sp));
            return Ok(());
        }
        self.expect_punct(Punctuator::LeftBrace)?;
        while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
            let item_start = self.token.span.start;
            let mut is_type = false;
            if self.is_contextual("type")
                && let Some(next) = self.peek_next()
                && !matches!(
                    next.kind,
                    TokenKind::Punctuator(Punctuator::Comma | Punctuator::RightBrace)
                )
                && !matches!(next.kind, TokenKind::Identifier(id) if id.raw == "as")
            {
                is_type = true;
                self.advance()?;
            }
            let (imported, imp_sp) = match &self.token.kind {
                TokenKind::String(_) => {
                    let s = self.decode_str_token(self.token.span)?;
                    let sp = self.token.span;
                    self.advance()?;
                    (s, sp)
                }
                _ => self.expect_ident_or_kw_name()?,
            };
            let local = if self.is_contextual("as") {
                self.advance()?;
                self.expect_ident_name()?.0
            } else {
                imported.clone()
            };
            let _ = imp_sp;
            named.push(UiImportItem {
                imported,
                local,
                is_type,
                span: Span::new(item_start, self.prev_end),
            });
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_punct(Punctuator::RightBrace)?;
        Ok(())
    }

    fn skip_import_attributes(&mut self) -> Result<(), UiDiagnostic> {
        if (self.is_kw(Keyword::With) || self.is_contextual("assert"))
            && !self.token.line_terminator_before
        {
            self.advance()?;
            if self.is_punct(Punctuator::LeftBrace) {
                self.skip_balanced_braces()?;
            }
        }
        Ok(())
    }

    fn parse_export_item(
        &mut self,
        exports: &mut Vec<UiReExportDecl>,
        local_exports: &mut Vec<(String, String, Span)>,
        decls: &mut Vec<UiTopDecl>,
    ) -> Result<(), UiDiagnostic> {
        let start = self.token.span.start;
        self.advance()?; // `export`

        // `export default ...`
        if self.is_kw(Keyword::Default) {
            self.advance()?;
            if self.is_kw(Keyword::Function) || self.async_fn_ahead() {
                if self.ts_fn_overload_ahead() {
                    self.skip_ts_fn_overload()?;
                    return Ok(());
                }
                let mut f = self.parse_fn_decl(true, start)?;
                f.is_default_export = true;
                decls.push(UiTopDecl::Fn(f));
                return Ok(());
            }
            if self.is_kw(Keyword::Class) {
                let c = self.parse_class_decl(true, start)?;
                decls.push(c);
                return Ok(());
            }
            let expr = self.parse_assign_expr()?;
            self.consume_semi()?;
            decls.push(UiTopDecl::DefaultExport {
                expr,
                span: Span::new(start, self.prev_end),
            });
            return Ok(());
        }

        // `export type { ... } [from "..."]` or `export type Alias = ...`
        if self.is_contextual("type")
            && let Some(next) = self.peek_next()
            && matches!(
                next.kind,
                TokenKind::Punctuator(Punctuator::LeftBrace | Punctuator::Multiply)
            )
        {
            self.advance()?; // `type`
            return self.parse_export_clause_or_star(true, start, exports, local_exports);
        }

        if self.is_punct(Punctuator::Multiply) || self.is_punct(Punctuator::LeftBrace) {
            return self.parse_export_clause_or_star(false, start, exports, local_exports);
        }

        if let Some(top) = self.try_parse_top_decl_at(true, start)? {
            decls.push(top);
            return Ok(());
        }

        Err(self.err_here("unsupported export declaration"))
    }

    fn parse_export_clause_or_star(
        &mut self,
        is_type_only: bool,
        start: Position,
        exports: &mut Vec<UiReExportDecl>,
        local_exports: &mut Vec<(String, String, Span)>,
    ) -> Result<(), UiDiagnostic> {
        if self.consume_punct(Punctuator::Multiply)? {
            let mut items = None;
            if self.is_contextual("as") {
                self.advance()?;
                let (alias, sp) = self.expect_ident_or_kw_name()?;
                items = Some(vec![("*".to_owned(), alias, sp)]);
            }
            if !self.is_contextual("from") {
                return Err(self.err_here("expected 'from' after 'export *'"));
            }
            self.advance()?;
            let spec = self.decode_str_token(self.token.span)?;
            self.advance()?;
            self.skip_import_attributes()?;
            self.consume_semi()?;
            exports.push(UiReExportDecl {
                specifier: spec,
                is_type_only,
                items,
                span: Span::new(start, self.prev_end),
            });
            return Ok(());
        }

        self.expect_punct(Punctuator::LeftBrace)?;
        let mut pairs = Vec::new();
        while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
            let item_start = self.token.span.start;
            if self.is_contextual("type")
                && let Some(next) = self.peek_next()
                && !matches!(
                    next.kind,
                    TokenKind::Punctuator(Punctuator::Comma | Punctuator::RightBrace)
                )
                && !matches!(next.kind, TokenKind::Identifier(id) if id.raw == "as")
            {
                self.advance()?;
            }
            let (local, _) = self.expect_ident_or_kw_name()?;
            let exported = if self.is_contextual("as") {
                self.advance()?;
                self.expect_ident_or_kw_name()?.0
            } else {
                local.clone()
            };
            pairs.push((local, exported, Span::new(item_start, self.prev_end)));
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_punct(Punctuator::RightBrace)?;
        if self.is_contextual("from") {
            self.advance()?;
            let spec = self.decode_str_token(self.token.span)?;
            self.advance()?;
            self.skip_import_attributes()?;
            self.consume_semi()?;
            exports.push(UiReExportDecl {
                specifier: spec,
                is_type_only,
                items: Some(pairs),
                span: Span::new(start, self.prev_end),
            });
        } else {
            self.consume_semi()?;
            if !is_type_only {
                local_exports.extend(pairs);
            }
        }
        Ok(())
    }

    fn try_parse_top_decl(&mut self, exported: bool) -> Result<Option<UiTopDecl>, UiDiagnostic> {
        let start = self.token.span.start;
        self.try_parse_top_decl_at(exported, start)
    }

    fn try_parse_top_decl_at(
        &mut self,
        exported: bool,
        start: Position,
    ) -> Result<Option<UiTopDecl>, UiDiagnostic> {
        // `declare ...` ambient declaration
        if self.is_contextual("declare")
            && let Some(next) = self.peek_next()
            && !next.line_terminator_before
        {
            self.advance()?;
            if self.is_contextual("interface") {
                return self
                    .parse_interface_decl(exported, start)
                    .map(|d| Some(UiTopDecl::Interface(d)));
            }
            if self.is_contextual("type") {
                return self
                    .parse_type_alias_decl(exported, start)
                    .map(|d| Some(UiTopDecl::TypeAlias(d)));
            }
            self.skip_ambient_stmt()?;
            return Ok(Some(UiTopDecl::Stmt(UiStmt::Empty(Span::new(
                start,
                self.prev_end,
            )))));
        }

        // `interface Name<T> extends ... { ... }`
        if self.is_contextual("interface")
            && let Some(next) = self.peek_next()
            && !next.line_terminator_before
            && matches!(next.kind, TokenKind::Identifier(_))
        {
            return self
                .parse_interface_decl(exported, start)
                .map(|d| Some(UiTopDecl::Interface(d)));
        }

        // `type Alias<T> = ...`
        if self.is_contextual("type") && self.type_alias_ahead() {
            return self
                .parse_type_alias_decl(exported, start)
                .map(|d| Some(UiTopDecl::TypeAlias(d)));
        }

        // `const enum Name { ... }`
        if self.is_kw(Keyword::Const)
            && let Some(next) = self.peek_next()
            && !next.line_terminator_before
            && matches!(next.kind, TokenKind::Keyword(Keyword::Enum))
        {
            self.advance()?; // `const`
            return self
                .parse_const_enum_decl(exported, start)
                .map(|d| Some(UiTopDecl::ConstEnum(d)));
        }

        // `enum Name { ... }`
        if self.is_kw(Keyword::Enum) {
            return self.parse_runtime_enum_decl(exported, start).map(Some);
        }

        // `[abstract] class Name { ... }`
        if self.is_kw(Keyword::Class)
            || (self.is_contextual("abstract")
                && self
                    .peek_next()
                    .is_some_and(|n| matches!(n.kind, TokenKind::Keyword(Keyword::Class))))
        {
            if self.is_contextual("abstract") {
                self.advance()?;
            }
            return self.parse_class_decl(exported, start).map(Some);
        }

        // `function ...` or `async function ...` (including TS overloads!)
        if self.is_kw(Keyword::Function) || self.async_fn_ahead() {
            if self.ts_fn_overload_ahead() {
                self.skip_ts_fn_overload()?;
                return Ok(Some(UiTopDecl::Stmt(UiStmt::Empty(Span::new(
                    start,
                    self.prev_end,
                )))));
            }
            return self
                .parse_fn_decl(exported, start)
                .map(|f| Some(UiTopDecl::Fn(f)));
        }

        // `const` / `let` / `var`
        if self.is_kw(Keyword::Const) || self.is_kw(Keyword::Let) || self.is_kw(Keyword::Var) {
            let kind = if self.is_kw(Keyword::Const) {
                VarDeclKind::Const
            } else if self.is_kw(Keyword::Let) {
                VarDeclKind::Let
            } else {
                VarDeclKind::Var
            };
            self.advance()?;
            let bindings = self.parse_var_binding_list()?;
            self.consume_semi()?;
            return Ok(Some(UiTopDecl::Var(UiTopVarDecl {
                kind,
                bindings,
                exported,
                span: Span::new(start, self.prev_end),
            })));
        }

        Ok(None)
    }

    fn type_alias_ahead(&self) -> bool {
        let mut clone = self.lexer.clone();
        clone.seek(self.token.span.end);
        let Ok(name_tok) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return false;
        };
        if name_tok.line_terminator_before || !matches!(name_tok.kind, TokenKind::Identifier(_)) {
            return false;
        }
        let Ok(after) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return false;
        };
        matches!(
            after.kind,
            TokenKind::Punctuator(Punctuator::Equal | Punctuator::Less)
        )
    }

    fn async_fn_ahead(&self) -> bool {
        self.is_contextual("async")
            && self.peek_next().is_some_and(|n| {
                !n.line_terminator_before && matches!(n.kind, TokenKind::Keyword(Keyword::Function))
            })
    }

    fn ts_fn_overload_ahead(&self) -> bool {
        let mut clone = self.lexer.clone();
        clone.seek(self.token.span.start);
        let Ok(mut tok) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return false;
        };
        if matches!(&tok.kind, TokenKind::Identifier(id) if id.raw == "async") {
            let Ok(next) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            tok = next;
        }
        if !matches!(tok.kind, TokenKind::Keyword(Keyword::Function)) {
            return false;
        }
        let Ok(mut tok) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return false;
        };
        if matches!(tok.kind, TokenKind::Punctuator(Punctuator::Multiply)) {
            let Ok(next) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            tok = next;
        }
        if matches!(tok.kind, TokenKind::Identifier(_) | TokenKind::Keyword(_)) {
            let Ok(next) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            tok = next;
        }
        if matches!(tok.kind, TokenKind::Punctuator(Punctuator::Less)) {
            let mut depth = 1i32;
            while depth > 0 {
                let Ok(t) = clone.next_token_with_goal(LexicalGoal::Div) else {
                    return false;
                };
                match t.kind {
                    TokenKind::Punctuator(Punctuator::Less) => depth += 1,
                    TokenKind::Punctuator(Punctuator::Greater) => depth -= 1,
                    TokenKind::Punctuator(Punctuator::ShiftRight) if depth >= 2 => depth -= 2,
                    TokenKind::Punctuator(Punctuator::UnsignedShiftRight) if depth >= 3 => {
                        depth -= 3;
                    }
                    TokenKind::Eof => return false,
                    _ => {}
                }
            }
            let Ok(next) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            tok = next;
        }
        if !matches!(tok.kind, TokenKind::Punctuator(Punctuator::LeftParen)) {
            return false;
        }
        let mut parens = 1i32;
        while parens > 0 {
            let Ok(t) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            match t.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => parens += 1,
                TokenKind::Punctuator(Punctuator::RightParen) => parens -= 1,
                TokenKind::Eof => return false,
                _ => {}
            }
        }
        let Ok(after) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return true;
        };
        if matches!(after.kind, TokenKind::Punctuator(Punctuator::LeftBrace)) {
            return false;
        }
        if matches!(after.kind, TokenKind::Punctuator(Punctuator::Semicolon)) {
            return true;
        }
        if matches!(after.kind, TokenKind::Punctuator(Punctuator::Colon)) {
            let mut brace_depth = 0i32;
            let mut angle_depth = 0i32;
            let mut paren_depth = 0i32;
            let mut expecting_type = true;
            loop {
                let Ok(t) = clone.next_token_with_goal(LexicalGoal::Div) else {
                    return true;
                };
                if brace_depth == 0 && angle_depth == 0 && paren_depth == 0 {
                    match &t.kind {
                        TokenKind::Punctuator(Punctuator::Semicolon) | TokenKind::Eof => {
                            return true;
                        }
                        TokenKind::Punctuator(Punctuator::LeftBrace) => {
                            if !expecting_type {
                                return false;
                            }
                            brace_depth += 1;
                            continue;
                        }
                        _ if !expecting_type && t.line_terminator_before => return true,
                        _ => {}
                    }
                }
                match &t.kind {
                    TokenKind::Punctuator(Punctuator::LeftBrace) => brace_depth += 1,
                    TokenKind::Punctuator(Punctuator::RightBrace) => {
                        brace_depth -= 1;
                        if brace_depth == 0 && angle_depth == 0 && paren_depth == 0 {
                            expecting_type = false;
                        }
                    }
                    TokenKind::Punctuator(Punctuator::LeftParen) => paren_depth += 1,
                    TokenKind::Punctuator(Punctuator::RightParen) => {
                        paren_depth -= 1;
                        if brace_depth == 0 && angle_depth == 0 && paren_depth == 0 {
                            expecting_type = false;
                        }
                    }
                    TokenKind::Punctuator(Punctuator::Less) if brace_depth == 0 => {
                        angle_depth += 1;
                    }
                    TokenKind::Punctuator(Punctuator::Greater)
                        if brace_depth == 0 && angle_depth > 0 =>
                    {
                        angle_depth -= 1;
                        if angle_depth == 0 {
                            expecting_type = false;
                        }
                    }
                    TokenKind::Eof => return true,
                    _ if brace_depth == 0 && angle_depth == 0 && paren_depth == 0 => {
                        expecting_type = matches!(
                            t.kind,
                            TokenKind::Punctuator(
                                Punctuator::BitOr
                                    | Punctuator::BitAnd
                                    | Punctuator::Arrow
                                    | Punctuator::Question
                                    | Punctuator::Colon
                            )
                        );
                    }
                    _ => {}
                }
            }
        }
        after.line_terminator_before
    }

    fn skip_ts_fn_overload(&mut self) -> Result<(), UiDiagnostic> {
        if self.is_contextual("async") {
            self.advance()?;
        }
        self.advance()?; // `function`
        let _ = self.consume_punct(Punctuator::Multiply)?;
        if matches!(
            self.token.kind,
            TokenKind::Identifier(_) | TokenKind::Keyword(_)
        ) {
            self.advance()?;
        }
        if self.is_punct(Punctuator::Less) {
            let _ = self.parse_type_params()?;
        }
        self.skip_balanced_parens()?;
        if self.consume_punct(Punctuator::Colon)? {
            let _ = self.parse_type()?;
        }
        self.consume_semi()
    }

    fn skip_ambient_stmt(&mut self) -> Result<(), UiDiagnostic> {
        let mut depth = 0i32;
        while !self.at_eof() {
            match self.token.kind {
                TokenKind::Punctuator(
                    Punctuator::LeftBrace | Punctuator::LeftParen | Punctuator::LeftBracket,
                ) => {
                    depth += 1;
                    self.advance()?;
                }
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    depth -= 1;
                    self.advance()?;
                    if depth <= 0 {
                        break;
                    }
                }
                TokenKind::Punctuator(Punctuator::RightParen | Punctuator::RightBracket) => {
                    depth = (depth - 1).max(0);
                    self.advance()?;
                }
                TokenKind::Punctuator(Punctuator::Semicolon) if depth == 0 => {
                    self.advance()?;
                    break;
                }
                _ => {
                    self.advance()?;
                    if depth == 0 && self.token.line_terminator_before {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn skip_balanced_braces(&mut self) -> Result<(), UiDiagnostic> {
        self.expect_punct(Punctuator::LeftBrace)?;
        let mut depth = 1i32;
        while depth > 0 && !self.at_eof() {
            if self.is_punct(Punctuator::LeftBrace) {
                depth += 1;
            } else if self.is_punct(Punctuator::RightBrace) {
                depth -= 1;
            }
            self.advance()?;
        }
        Ok(())
    }

    fn skip_balanced_parens(&mut self) -> Result<(), UiDiagnostic> {
        self.expect_punct(Punctuator::LeftParen)?;
        let mut depth = 1i32;
        while depth > 0 && !self.at_eof() {
            if self.is_punct(Punctuator::LeftParen) {
                depth += 1;
            } else if self.is_punct(Punctuator::RightParen) {
                depth -= 1;
            }
            self.advance()?;
        }
        Ok(())
    }

    // ---- TypeScript Type Grammar ----

    fn at_type_gt(&self) -> bool {
        matches!(
            self.token.kind,
            TokenKind::Punctuator(
                Punctuator::Greater
                    | Punctuator::ShiftRight
                    | Punctuator::UnsignedShiftRight
                    | Punctuator::GreaterEqual
            )
        )
    }

    fn expect_type_gt(&mut self) -> Result<Position, UiDiagnostic> {
        let sp = self.token.span;
        match self.token.kind {
            TokenKind::Punctuator(Punctuator::Greater) => {
                let end = sp.end;
                self.advance()?;
                Ok(end)
            }
            TokenKind::Punctuator(
                Punctuator::ShiftRight
                | Punctuator::UnsignedShiftRight
                | Punctuator::GreaterEqual
                | Punctuator::ShiftRightAssign
                | Punctuator::UnsignedShiftRightAssign,
            ) => {
                let split_end = Position {
                    byte_offset: sp.start.byte_offset + 1,
                    line: sp.start.line,
                    column: sp.start.column + 1,
                };
                self.seek_div(split_end)?;
                Ok(split_end)
            }
            _ => Err(self.err_here("expected '>' in TypeScript type")),
        }
    }

    fn parse_type_params(&mut self) -> Result<Vec<String>, UiDiagnostic> {
        self.expect_punct(Punctuator::Less)?;
        let mut params = Vec::new();
        while !self.at_type_gt() && !self.at_eof() {
            if self.is_kw(Keyword::In) || self.is_kw(Keyword::Const) || self.is_contextual("out") {
                self.advance()?;
            }
            if self.is_kw(Keyword::Const) {
                self.advance()?;
            }
            let (name, _) = self.expect_ident_name()?;
            params.push(name);
            if self.is_kw(Keyword::Extends) {
                self.advance()?;
                let _ = self.parse_type()?;
            }
            if self.consume_punct(Punctuator::Equal)? {
                let _ = self.parse_type()?;
            }
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        let _ = self.expect_type_gt()?;
        Ok(params)
    }

    fn parse_type_args(&mut self) -> Result<(Vec<UiType>, Position), UiDiagnostic> {
        self.expect_punct(Punctuator::Less)?;
        let mut args = Vec::new();
        while !self.at_type_gt() && !self.at_eof() {
            args.push(self.parse_type()?);
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        let end = self.expect_type_gt()?;
        Ok((args, end))
    }

    fn parse_interface_decl(
        &mut self,
        exported: bool,
        start: Position,
    ) -> Result<UiInterfaceDecl, UiDiagnostic> {
        self.advance()?; // `interface`
        let (name, _) = self.expect_ident_name()?;
        let type_params = if self.is_punct(Punctuator::Less) {
            self.parse_type_params()?
        } else {
            Vec::new()
        };
        let mut extends = Vec::new();
        if self.is_kw(Keyword::Extends) {
            self.advance()?;
            loop {
                extends.push(self.parse_primary_type()?);
                if !self.consume_punct(Punctuator::Comma)? {
                    break;
                }
            }
        }
        let obj = self.parse_object_type()?;
        Ok(UiInterfaceDecl {
            name,
            type_params,
            extends,
            obj,
            exported,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_type_alias_decl(
        &mut self,
        exported: bool,
        start: Position,
    ) -> Result<UiTypeAliasDecl, UiDiagnostic> {
        self.advance()?; // `type`
        let (name, _) = self.expect_ident_name()?;
        let type_params = if self.is_punct(Punctuator::Less) {
            self.parse_type_params()?
        } else {
            Vec::new()
        };
        self.expect_punct(Punctuator::Equal)?;
        let ty = self.parse_type()?;
        self.consume_semi()?;
        Ok(UiTypeAliasDecl {
            name,
            type_params,
            ty,
            exported,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_const_enum_decl(
        &mut self,
        exported: bool,
        start: Position,
    ) -> Result<UiConstEnumDecl, UiDiagnostic> {
        self.advance()?; // `enum`
        let (name, _) = self.expect_ident_name()?;
        self.expect_punct(Punctuator::LeftBrace)?;
        let mut members: Vec<(String, ConstEnumValue)> = Vec::new();
        let mut next_int: Option<i32> = Some(0);
        while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
            let member_name = match &self.token.kind {
                TokenKind::String(_) => {
                    let s = self.decode_str_token(self.token.span)?;
                    self.advance()?;
                    s
                }
                _ => self.expect_ident_or_kw_name()?.0,
            };
            let val = if self.consume_punct(Punctuator::Equal)? {
                let neg = self.consume_punct(Punctuator::Minus)?;
                if !neg {
                    let _ = self.consume_punct(Punctuator::Plus)?;
                }
                match &self.token.kind {
                    TokenKind::Number(num) => {
                        let parsed = parse_number(num).map_err(|m| self.err_here(m))?;
                        self.advance()?;
                        match parsed {
                            PrimitiveValue::Int(i) => {
                                let v = if neg { -i } else { i };
                                next_int = v.checked_add(1);
                                ConstEnumValue::Int(v)
                            }
                            PrimitiveValue::Float(f) => {
                                next_int = None;
                                ConstEnumValue::Float(if neg { -f } else { f })
                            }
                            _ => ConstEnumValue::Int(0),
                        }
                    }
                    TokenKind::String(_) => {
                        let s = self.decode_str_token(self.token.span)?;
                        self.advance()?;
                        next_int = None;
                        ConstEnumValue::Str(s)
                    }
                    TokenKind::Identifier(id) => {
                        let ref_name = self.ident_text(id);
                        self.advance()?;
                        let found = members
                            .iter()
                            .find(|(k, _)| *k == ref_name)
                            .map(|(_, v)| v.clone())
                            .unwrap_or(ConstEnumValue::Int(0));
                        match (neg, found) {
                            (false, ConstEnumValue::Int(i)) => {
                                next_int = i.checked_add(1);
                                ConstEnumValue::Int(i)
                            }
                            (true, ConstEnumValue::Int(i)) => {
                                next_int = (-i).checked_add(1);
                                ConstEnumValue::Int(-i)
                            }
                            (neg_f, ConstEnumValue::Float(f)) => {
                                next_int = None;
                                ConstEnumValue::Float(if neg_f { -f } else { f })
                            }
                            (_, ConstEnumValue::Str(s)) => {
                                next_int = None;
                                ConstEnumValue::Str(s)
                            }
                        }
                    }
                    _ => return Err(self.err_here("invalid const enum initializer")),
                }
            } else {
                let i = next_int.unwrap_or(0);
                next_int = i.checked_add(1);
                ConstEnumValue::Int(i)
            };
            members.push((member_name, val));
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_punct(Punctuator::RightBrace)?;
        Ok(UiConstEnumDecl {
            name,
            members,
            exported,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_runtime_enum_decl(
        &mut self,
        exported: bool,
        start: Position,
    ) -> Result<UiTopDecl, UiDiagnostic> {
        self.advance()?; // `enum`
        let (name, _) = self.expect_ident_name()?;
        self.skip_balanced_braces()?;
        Ok(UiTopDecl::RuntimeEnum {
            name,
            exported,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_class_decl(
        &mut self,
        exported: bool,
        start: Position,
    ) -> Result<UiTopDecl, UiDiagnostic> {
        self.advance()?; // `class`
        let name = if matches!(self.token.kind, TokenKind::Identifier(_)) {
            self.expect_ident_name()?.0
        } else {
            "<anonymous>".to_owned()
        };
        while !self.is_punct(Punctuator::LeftBrace) && !self.at_eof() {
            self.advance()?;
        }
        self.skip_balanced_braces()?;
        Ok(UiTopDecl::ClassDecl {
            name,
            exported,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_type(&mut self) -> Result<UiType, UiDiagnostic> {
        let start = self.token.span.start;
        if self.is_contextual("asserts")
            && let Some(next) = self.peek_next()
            && !next.line_terminator_before
            && matches!(
                next.kind,
                TokenKind::Identifier(_) | TokenKind::Keyword(Keyword::This)
            )
        {
            self.advance()?;
            self.advance()?;
            if self.is_contextual("is") {
                self.advance()?;
                let _ = self.parse_type()?;
            }
            return Ok(UiType::Boolean(Span::new(start, self.prev_end)));
        }

        let ty = self.parse_union_type()?;

        if self.is_contextual("is") && !self.token.line_terminator_before {
            self.advance()?;
            let _ = self.parse_type()?;
            return Ok(UiType::Boolean(Span::new(start, self.prev_end)));
        }
        if self.is_kw(Keyword::Extends) {
            self.advance()?;
            let _ = self.parse_union_type()?;
            self.expect_punct(Punctuator::Question)?;
            let t1 = self.parse_type()?;
            self.expect_punct(Punctuator::Colon)?;
            let t2 = self.parse_type()?;
            let end = self.prev_end;
            return Ok(UiType::Union(vec![t1, t2], Span::new(start, end)));
        }
        Ok(ty)
    }

    fn parse_union_type(&mut self) -> Result<UiType, UiDiagnostic> {
        let start = self.token.span.start;
        let _ = self.consume_punct(Punctuator::BitOr)?;
        let first = self.parse_intersection_type()?;
        if !self.is_punct(Punctuator::BitOr) {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.consume_punct(Punctuator::BitOr)? {
            items.push(self.parse_intersection_type()?);
        }
        Ok(UiType::Union(items, Span::new(start, self.prev_end)))
    }

    fn parse_intersection_type(&mut self) -> Result<UiType, UiDiagnostic> {
        let start = self.token.span.start;
        let _ = self.consume_punct(Punctuator::BitAnd)?;
        let first = self.parse_postfix_type()?;
        if !self.is_punct(Punctuator::BitAnd) {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.consume_punct(Punctuator::BitAnd)? {
            items.push(self.parse_postfix_type()?);
        }
        Ok(UiType::Intersection(items, Span::new(start, self.prev_end)))
    }

    fn parse_postfix_type(&mut self) -> Result<UiType, UiDiagnostic> {
        let start = self.token.span.start;
        while self.is_contextual("readonly")
            || self.is_contextual("keyof")
            || self.is_contextual("unique")
            || self.is_contextual("infer")
        {
            let is_keyof = self.is_contextual("keyof");
            self.advance()?;
            if is_keyof {
                let _ = self.parse_postfix_type()?;
                return Ok(UiType::String(Span::new(start, self.prev_end)));
            }
        }
        let mut ty = self.parse_primary_type()?;
        while self.is_punct(Punctuator::LeftBracket) && !self.token.line_terminator_before {
            self.advance()?;
            if self.consume_punct(Punctuator::RightBracket)? {
                ty = UiType::Array(Box::new(ty), Span::new(start, self.prev_end));
            } else {
                let _ = self.parse_type()?;
                self.expect_punct(Punctuator::RightBracket)?;
                ty = UiType::Unknown(Span::new(start, self.prev_end));
            }
        }
        Ok(ty)
    }

    fn parse_primary_type(&mut self) -> Result<UiType, UiDiagnostic> {
        let sp = self.token.span;
        match &self.token.kind {
            TokenKind::Punctuator(Punctuator::LeftParen) => {
                self.advance()?;
                if self.consume_punct(Punctuator::RightParen)? {
                    self.expect_punct(Punctuator::Arrow)?;
                    let ret = self.parse_type()?;
                    return Ok(UiType::Function {
                        params: Vec::new(),
                        ret: Box::new(ret),
                        span: Span::new(sp.start, self.prev_end),
                    });
                }
                let is_fn_params = self.is_punct(Punctuator::Ellipsis)
                    || (matches!(
                        self.token.kind,
                        TokenKind::Identifier(_) | TokenKind::Keyword(Keyword::This)
                    ) && self.peek_next().is_some_and(|n| {
                        matches!(
                            n.kind,
                            TokenKind::Punctuator(Punctuator::Colon | Punctuator::Question)
                        )
                    }));
                if is_fn_params {
                    let params = self.parse_fn_type_params()?;
                    self.expect_punct(Punctuator::RightParen)?;
                    self.expect_punct(Punctuator::Arrow)?;
                    let ret = self.parse_type()?;
                    return Ok(UiType::Function {
                        params,
                        ret: Box::new(ret),
                        span: Span::new(sp.start, self.prev_end),
                    });
                }
                let inner = self.parse_type()?;
                if self.consume_punct(Punctuator::Comma)? {
                    let rest = self.parse_fn_type_params()?;
                    let mut params = vec![("_".to_owned(), inner)];
                    params.extend(rest);
                    self.expect_punct(Punctuator::RightParen)?;
                    self.expect_punct(Punctuator::Arrow)?;
                    let ret = self.parse_type()?;
                    return Ok(UiType::Function {
                        params,
                        ret: Box::new(ret),
                        span: Span::new(sp.start, self.prev_end),
                    });
                }
                self.expect_punct(Punctuator::RightParen)?;
                if self.consume_punct(Punctuator::Arrow)? {
                    let ret = self.parse_type()?;
                    return Ok(UiType::Function {
                        params: vec![("_".to_owned(), inner)],
                        ret: Box::new(ret),
                        span: Span::new(sp.start, self.prev_end),
                    });
                }
                Ok(inner)
            }
            TokenKind::Punctuator(Punctuator::Less) => {
                let _ = self.parse_type_params()?;
                self.expect_punct(Punctuator::LeftParen)?;
                let params = if self.is_punct(Punctuator::RightParen) {
                    Vec::new()
                } else {
                    self.parse_fn_type_params()?
                };
                self.expect_punct(Punctuator::RightParen)?;
                self.expect_punct(Punctuator::Arrow)?;
                let ret = self.parse_type()?;
                Ok(UiType::Function {
                    params,
                    ret: Box::new(ret),
                    span: Span::new(sp.start, self.prev_end),
                })
            }
            TokenKind::Keyword(Keyword::New) => {
                self.advance()?;
                if self.is_punct(Punctuator::Less) {
                    let _ = self.parse_type_params()?;
                }
                self.expect_punct(Punctuator::LeftParen)?;
                let params = if self.is_punct(Punctuator::RightParen) {
                    Vec::new()
                } else {
                    self.parse_fn_type_params()?
                };
                self.expect_punct(Punctuator::RightParen)?;
                self.expect_punct(Punctuator::Arrow)?;
                let ret = self.parse_type()?;
                Ok(UiType::Function {
                    params,
                    ret: Box::new(ret),
                    span: Span::new(sp.start, self.prev_end),
                })
            }
            TokenKind::Punctuator(Punctuator::LeftBrace) => {
                self.parse_object_type().map(UiType::Object)
            }
            TokenKind::Punctuator(Punctuator::LeftBracket) => {
                self.advance()?;
                let mut elems = Vec::new();
                while !self.is_punct(Punctuator::RightBracket) && !self.at_eof() {
                    let _ = self.consume_punct(Punctuator::Ellipsis)?;
                    // Optional tuple element label `route: Focus<R>` or `x?: T`
                    if matches!(self.token.kind, TokenKind::Identifier(_))
                        && let Some(next) = self.peek_next()
                    {
                        let has_label = match next.kind {
                            TokenKind::Punctuator(Punctuator::Colon) => true,
                            TokenKind::Punctuator(Punctuator::Question) => {
                                let mut cl = self.lexer.clone();
                                cl.seek(next.span.end);
                                cl.next_token_with_goal(LexicalGoal::Div).is_ok_and(|t| {
                                    matches!(t.kind, TokenKind::Punctuator(Punctuator::Colon))
                                })
                            }
                            _ => false,
                        };
                        if has_label {
                            self.advance()?;
                            let _ = self.consume_punct(Punctuator::Question)?;
                            self.expect_punct(Punctuator::Colon)?;
                        }
                    }
                    elems.push(self.parse_type()?);
                    let _ = self.consume_punct(Punctuator::Question)?;
                    if !self.consume_punct(Punctuator::Comma)? {
                        break;
                    }
                }
                self.expect_punct(Punctuator::RightBracket)?;
                Ok(UiType::Tuple(elems, Span::new(sp.start, self.prev_end)))
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.advance()?;
                Ok(UiType::Null(sp))
            }
            TokenKind::Keyword(Keyword::Void) => {
                self.advance()?;
                Ok(UiType::Void(sp))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.advance()?;
                Ok(UiType::BoolLit(true, sp))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.advance()?;
                Ok(UiType::BoolLit(false, sp))
            }
            TokenKind::Keyword(Keyword::This | Keyword::Const) => {
                self.advance()?;
                Ok(UiType::Unknown(sp))
            }
            TokenKind::Keyword(Keyword::Typeof) => {
                self.advance()?;
                if matches!(
                    self.token.kind,
                    TokenKind::Identifier(_) | TokenKind::Keyword(Keyword::This)
                ) {
                    self.advance()?;
                    while self.consume_punct(Punctuator::Dot)? {
                        let _ = self.expect_ident_or_kw_name()?;
                    }
                    if self.is_punct(Punctuator::Less) {
                        let _ = self.parse_type_args()?;
                    }
                }
                Ok(UiType::Unknown(Span::new(sp.start, self.prev_end)))
            }
            TokenKind::String(_) => {
                let s = self.decode_str_token(sp)?;
                self.advance()?;
                Ok(UiType::StringLit(s, sp))
            }
            TokenKind::Number(num) => {
                let n = match parse_number(num).map_err(|m| self.err_here(m))? {
                    PrimitiveValue::Int(i) => f64::from(i),
                    PrimitiveValue::Float(f) => f,
                    _ => 0.0,
                };
                self.advance()?;
                Ok(UiType::NumberLit(n, sp))
            }
            TokenKind::Punctuator(Punctuator::Minus | Punctuator::Plus) => {
                let neg = self.is_punct(Punctuator::Minus);
                self.advance()?;
                if let TokenKind::Number(num) = &self.token.kind {
                    let n = match parse_number(num).map_err(|m| self.err_here(m))? {
                        PrimitiveValue::Int(i) => f64::from(i),
                        PrimitiveValue::Float(f) => f,
                        _ => 0.0,
                    };
                    self.advance()?;
                    Ok(UiType::NumberLit(
                        if neg { -n } else { n },
                        Span::new(sp.start, self.prev_end),
                    ))
                } else {
                    Err(self.err_here("expected numeric literal in type"))
                }
            }
            TokenKind::Template(part) => {
                let kind = part.kind;
                self.advance()?;
                if kind == TemplatePartKind::Head {
                    loop {
                        let _ = self.parse_type()?;
                        if !self.is_punct(Punctuator::RightBrace) {
                            return Err(self.err_here("expected '}' in template type"));
                        }
                        self.advance_with_goal(LexicalGoal::TemplateContinuation)?;
                        match &self.token.kind {
                            TokenKind::Template(tp) if tp.kind == TemplatePartKind::Middle => {
                                self.advance()?;
                            }
                            TokenKind::Template(tp) if tp.kind == TemplatePartKind::Tail => {
                                self.advance()?;
                                break;
                            }
                            _ => return Err(self.err_here("malformed template literal type")),
                        }
                    }
                }
                Ok(UiType::String(Span::new(sp.start, self.prev_end)))
            }
            TokenKind::Identifier(id) => {
                let mut name = self.ident_text(id);
                let has_escape = id.has_escape;
                self.advance()?;
                while self.consume_punct(Punctuator::Dot)? {
                    let (part, _) = self.expect_ident_or_kw_name()?;
                    name.push('.');
                    name.push_str(&part);
                }
                let type_args = if self.is_punct(Punctuator::Less) {
                    self.parse_type_args()?.0
                } else {
                    Vec::new()
                };
                let full_span = Span::new(sp.start, self.prev_end);
                if !has_escape && type_args.is_empty() {
                    match name.as_str() {
                        "number" | "f32" | "float32" => return Ok(UiType::Number(full_span)),
                        "boolean" => return Ok(UiType::Boolean(full_span)),
                        "string" => return Ok(UiType::String(full_span)),
                        "undefined" => return Ok(UiType::Undefined(full_span)),
                        "never" => return Ok(UiType::Never(full_span)),
                        "any" => return Ok(UiType::Any(full_span)),
                        "unknown" => return Ok(UiType::Unknown(full_span)),
                        _ => {}
                    }
                }
                if !has_escape
                    && matches!(name.as_str(), "Array" | "ReadonlyArray")
                    && type_args.len() == 1
                {
                    let inner = type_args.into_iter().next().expect("len == 1");
                    return Ok(UiType::Array(Box::new(inner), full_span));
                }
                if !has_escape && name == "Readonly" && type_args.len() == 1 {
                    return Ok(type_args.into_iter().next().expect("len == 1"));
                }
                Ok(UiType::Ref {
                    name,
                    type_args,
                    span: full_span,
                })
            }
            _ => Err(self.err_here("expected TypeScript type")),
        }
    }

    fn parse_fn_type_params(&mut self) -> Result<Vec<(String, UiType)>, UiDiagnostic> {
        let mut out = Vec::new();
        while !self.is_punct(Punctuator::RightParen) && !self.at_eof() {
            let _ = self.consume_punct(Punctuator::Ellipsis)?;
            let pname = if matches!(
                self.token.kind,
                TokenKind::Punctuator(Punctuator::LeftBrace | Punctuator::LeftBracket)
            ) {
                self.skip_type_pattern()?;
                "_".to_owned()
            } else {
                self.expect_ident_or_kw_name()?.0
            };
            let _ = self.consume_punct(Punctuator::Question)?;
            let pty = if self.consume_punct(Punctuator::Colon)? {
                self.parse_type()?
            } else {
                UiType::Unknown(self.token.span)
            };
            out.push((pname, pty));
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        Ok(out)
    }

    fn skip_type_pattern(&mut self) -> Result<(), UiDiagnostic> {
        let mut depth = 0i32;
        loop {
            match self.token.kind {
                TokenKind::Punctuator(
                    Punctuator::LeftBrace | Punctuator::LeftBracket | Punctuator::LeftParen,
                ) => {
                    depth += 1;
                    self.advance()?;
                }
                TokenKind::Punctuator(
                    Punctuator::RightBrace | Punctuator::RightBracket | Punctuator::RightParen,
                ) => {
                    depth -= 1;
                    self.advance()?;
                    if depth <= 0 {
                        break;
                    }
                }
                TokenKind::Eof => break,
                _ => self.advance()?,
            }
        }
        Ok(())
    }

    fn parse_object_type(&mut self) -> Result<UiObjectType, UiDiagnostic> {
        let start = self.token.span.start;
        self.expect_punct(Punctuator::LeftBrace)?;
        let mut fields = Vec::new();
        let mut index_signature = None;
        let mut mapped_type = None;
        let mut method_signature = None;

        while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
            if self.consume_punct(Punctuator::Semicolon)?
                || self.consume_punct(Punctuator::Comma)?
            {
                continue;
            }
            let m_start = self.token.span.start;
            // Call / construct signature
            if self.is_punct(Punctuator::LeftParen)
                || self.is_punct(Punctuator::Less)
                || self.is_kw(Keyword::New)
            {
                if self.is_kw(Keyword::New) {
                    self.advance()?;
                }
                if self.is_punct(Punctuator::Less) {
                    let _ = self.parse_type_params()?;
                }
                if self.is_punct(Punctuator::LeftParen) {
                    self.skip_balanced_parens()?;
                }
                if self.consume_punct(Punctuator::Colon)? {
                    let _ = self.parse_type()?;
                }
                method_signature.get_or_insert(Span::new(m_start, self.prev_end));
                continue;
            }

            if self.is_punct(Punctuator::Plus) || self.is_punct(Punctuator::Minus) {
                self.advance()?;
            }
            let readonly = if self.is_contextual("readonly") {
                self.advance()?;
                true
            } else {
                false
            };

            if self.is_punct(Punctuator::LeftBracket) {
                // Index signature `[k: string]: T` or mapped type `[K in keyof T]: U`
                let mut is_mapped = false;
                self.advance()?;
                let mut depth = 1i32;
                while depth > 0 && !self.at_eof() {
                    if self.is_kw(Keyword::In) {
                        is_mapped = true;
                    }
                    if self.is_punct(Punctuator::LeftBracket) {
                        depth += 1;
                    } else if self.is_punct(Punctuator::RightBracket) {
                        depth -= 1;
                    }
                    self.advance()?;
                }
                let _ = self.consume_punct(Punctuator::Plus)?;
                let _ = self.consume_punct(Punctuator::Minus)?;
                let _ = self.consume_punct(Punctuator::Question)?;
                if self.consume_punct(Punctuator::Colon)? {
                    let _ = self.parse_type()?;
                }
                let sig_span = Span::new(m_start, self.prev_end);
                if is_mapped {
                    mapped_type.get_or_insert(sig_span);
                } else {
                    index_signature.get_or_insert(sig_span);
                }
                continue;
            }

            // Accessor prefix `get x(): T` / `set x(v: T)`
            if (self.is_contextual("get") || self.is_contextual("set"))
                && self.peek_next().is_some_and(|n| {
                    !matches!(
                        n.kind,
                        TokenKind::Punctuator(
                            Punctuator::Colon | Punctuator::Question | Punctuator::LeftParen
                        )
                    )
                })
            {
                self.advance()?;
            }

            let fname = match &self.token.kind {
                TokenKind::String(_) => {
                    let s = self.decode_str_token(self.token.span)?;
                    self.advance()?;
                    s
                }
                TokenKind::Number(num) => {
                    let s = num.raw.to_owned();
                    self.advance()?;
                    s
                }
                _ => self.expect_ident_or_kw_name()?.0,
            };

            let optional_span = if self.is_punct(Punctuator::Question) {
                let qsp = self.token.span;
                self.advance()?;
                Some(qsp)
            } else {
                None
            };
            let optional = optional_span.is_some();

            if self.is_punct(Punctuator::Less) || self.is_punct(Punctuator::LeftParen) {
                if self.is_punct(Punctuator::Less) {
                    let _ = self.parse_type_params()?;
                }
                self.skip_balanced_parens()?;
                if self.consume_punct(Punctuator::Colon)? {
                    let _ = self.parse_type()?;
                }
                method_signature.get_or_insert(Span::new(m_start, self.prev_end));
            } else {
                let fty = if self.consume_punct(Punctuator::Colon)? {
                    self.parse_type()?
                } else {
                    UiType::Any(Span::new(m_start, self.prev_end))
                };
                let f_span = Span::new(m_start, self.prev_end);
                fields.push(UiFieldDecl {
                    name: fname,
                    ty: fty,
                    optional,
                    optional_span,
                    readonly,
                    span: f_span,
                });
            }
            let _ = self.consume_punct(Punctuator::Semicolon)?;
            let _ = self.consume_punct(Punctuator::Comma)?;
        }
        self.expect_punct(Punctuator::RightBrace)?;
        Ok(UiObjectType {
            fields,
            index_signature,
            mapped_type,
            method_signature,
            span: Span::new(start, self.prev_end),
        })
    }

    // ---- Bindings, Functions & Statements ----

    fn parse_binding_pattern(&mut self) -> Result<UiBindingPattern, UiDiagnostic> {
        let start = self.token.span.start;
        if self.consume_punct(Punctuator::LeftBrace)? {
            let mut props = Vec::new();
            while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
                let p_start = self.token.span.start;
                if self.consume_punct(Punctuator::Ellipsis)? {
                    let (rest_name, rsp) = self.expect_ident_name()?;
                    props.push(UiObjectPatternProp {
                        key: rest_name.clone(),
                        target: UiBindingPattern::Ident(rest_name, rsp),
                        default: None,
                        is_rest: true,
                        span: Span::new(p_start, self.prev_end),
                    });
                    let _ = self.consume_punct(Punctuator::Comma)?;
                    break;
                }
                let (key, ksp) = match &self.token.kind {
                    TokenKind::String(_) => {
                        let s = self.decode_str_token(self.token.span)?;
                        let sp = self.token.span;
                        self.advance()?;
                        (s, sp)
                    }
                    _ => self.expect_ident_or_kw_name()?,
                };
                let target = if self.consume_punct(Punctuator::Colon)? {
                    self.parse_binding_pattern()?
                } else {
                    UiBindingPattern::Ident(key.clone(), ksp)
                };
                let default = if self.consume_punct(Punctuator::Equal)? {
                    Some(self.parse_assign_allow_in()?)
                } else {
                    None
                };
                props.push(UiObjectPatternProp {
                    key,
                    target,
                    default,
                    is_rest: false,
                    span: Span::new(p_start, self.prev_end),
                });
                if !self.consume_punct(Punctuator::Comma)? {
                    break;
                }
            }
            self.expect_punct(Punctuator::RightBrace)?;
            return Ok(UiBindingPattern::Object(
                props,
                Span::new(start, self.prev_end),
            ));
        }
        if self.consume_punct(Punctuator::LeftBracket)? {
            let mut elems = Vec::new();
            while !self.is_punct(Punctuator::RightBracket) && !self.at_eof() {
                if self.consume_punct(Punctuator::Comma)? {
                    elems.push(None);
                    continue;
                }
                let _ = self.consume_punct(Punctuator::Ellipsis)?;
                let pat = self.parse_binding_pattern()?;
                if self.consume_punct(Punctuator::Equal)? {
                    let _ = self.parse_assign_allow_in()?;
                }
                elems.push(Some(pat));
                if !self.consume_punct(Punctuator::Comma)? {
                    break;
                }
            }
            self.expect_punct(Punctuator::RightBracket)?;
            return Ok(UiBindingPattern::Array(
                elems,
                Span::new(start, self.prev_end),
            ));
        }
        let (name, sp) = self.expect_ident_name()?;
        Ok(UiBindingPattern::Ident(name, sp))
    }

    fn parse_var_binding_list(&mut self) -> Result<Vec<UiLocalBinding>, UiDiagnostic> {
        let mut list = Vec::new();
        loop {
            let b_start = self.token.span.start;
            let pattern = self.parse_binding_pattern()?;
            // Definite assignment assertion `let x!: T`
            if self.is_punct(Punctuator::Not) && !self.token.line_terminator_before {
                self.advance()?;
            }
            let ty = if self.consume_punct(Punctuator::Colon)? {
                Some(self.parse_type()?)
            } else {
                None
            };
            let init = if self.consume_punct(Punctuator::Equal)? {
                Some(self.parse_assign_expr()?)
            } else {
                None
            };
            list.push(UiLocalBinding {
                pattern,
                ty,
                init,
                span: Span::new(b_start, self.prev_end),
            });
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        Ok(list)
    }

    fn parse_param_list(&mut self) -> Result<Vec<UiParam>, UiDiagnostic> {
        self.expect_punct(Punctuator::LeftParen)?;
        let mut params = Vec::new();
        while !self.is_punct(Punctuator::RightParen) && !self.at_eof() {
            let p_start = self.token.span.start;
            // Skip TS `this: Foo` fake parameter
            if self.is_kw(Keyword::This) {
                self.advance()?;
                if self.consume_punct(Punctuator::Colon)? {
                    let _ = self.parse_type()?;
                }
                if !self.consume_punct(Punctuator::Comma)? {
                    break;
                }
                continue;
            }
            let is_rest = self.consume_punct(Punctuator::Ellipsis)?;
            let pattern = self.parse_binding_pattern()?;
            let optional = !is_rest && self.consume_punct(Punctuator::Question)?;
            let ty = if self.consume_punct(Punctuator::Colon)? {
                Some(self.parse_type()?)
            } else {
                None
            };
            let default = if self.consume_punct(Punctuator::Equal)? {
                Some(self.parse_assign_allow_in()?)
            } else {
                None
            };
            params.push(UiParam {
                pattern,
                ty,
                optional,
                is_rest,
                default,
                span: Span::new(p_start, self.prev_end),
            });
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_punct(Punctuator::RightParen)?;
        Ok(params)
    }

    fn parse_fn_decl(&mut self, exported: bool, start: Position) -> Result<UiFnDecl, UiDiagnostic> {
        let is_async = if self.is_contextual("async") {
            self.advance()?;
            true
        } else {
            false
        };
        self.advance()?; // `function`
        let is_generator = self.consume_punct(Punctuator::Multiply)?;
        let name = if matches!(self.token.kind, TokenKind::Identifier(_)) {
            self.expect_ident_name()?.0
        } else {
            "default".to_owned()
        };
        let type_params = if self.is_punct(Punctuator::Less) {
            self.parse_type_params()?
        } else {
            Vec::new()
        };
        let params = self.parse_param_list()?;
        let ret_ty = if self.consume_punct(Punctuator::Colon)? {
            Some(self.parse_type()?)
        } else {
            None
        };
        let body = self.parse_block_stmts()?;
        Ok(UiFnDecl {
            name,
            type_params,
            params,
            ret_ty,
            is_async,
            is_generator,
            body,
            exported,
            is_default_export: false,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_block_stmts(&mut self) -> Result<Vec<UiStmt>, UiDiagnostic> {
        self.expect_punct(Punctuator::LeftBrace)?;
        let mut stmts = Vec::new();
        while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
            if self.consume_punct(Punctuator::Semicolon)? {
                continue;
            }
            // Allow local type/interface declarations inside blocks
            if self.is_contextual("type") && self.type_alias_ahead() {
                let start = self.token.span.start;
                let _ = self.parse_type_alias_decl(false, start)?;
                continue;
            }
            if self.is_contextual("interface")
                && self.peek_next().is_some_and(|n| {
                    !n.line_terminator_before && matches!(n.kind, TokenKind::Identifier(_))
                })
            {
                let start = self.token.span.start;
                let _ = self.parse_interface_decl(false, start)?;
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        self.expect_punct(Punctuator::RightBrace)?;
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<UiStmt, UiDiagnostic> {
        let start = self.token.span.start;
        if self.consume_punct(Punctuator::Semicolon)? {
            return Ok(UiStmt::Empty(Span::new(start, self.prev_end)));
        }
        if self.is_punct(Punctuator::LeftBrace) {
            let stmts = self.parse_block_stmts()?;
            return Ok(UiStmt::Block(stmts, Span::new(start, self.prev_end)));
        }
        if self.is_kw(Keyword::Const) || self.is_kw(Keyword::Let) || self.is_kw(Keyword::Var) {
            if self.is_kw(Keyword::Const)
                && self
                    .peek_next()
                    .is_some_and(|n| matches!(n.kind, TokenKind::Keyword(Keyword::Enum)))
            {
                self.advance()?;
                let _ = self.parse_const_enum_decl(false, start)?;
                return Ok(UiStmt::Empty(Span::new(start, self.prev_end)));
            }
            let kind = if self.is_kw(Keyword::Const) {
                VarDeclKind::Const
            } else if self.is_kw(Keyword::Let) {
                VarDeclKind::Let
            } else {
                VarDeclKind::Var
            };
            self.advance()?;
            let decls = self.parse_var_binding_list()?;
            self.consume_semi()?;
            return Ok(UiStmt::Var {
                kind,
                decls,
                span: Span::new(start, self.prev_end),
            });
        }
        if self.is_kw(Keyword::Function) || self.async_fn_ahead() {
            if self.ts_fn_overload_ahead() {
                self.skip_ts_fn_overload()?;
                return Ok(UiStmt::Empty(Span::new(start, self.prev_end)));
            }
            let f = self.parse_fn_decl(false, start)?;
            return Ok(UiStmt::Fn(Box::new(f)));
        }
        if self.is_kw(Keyword::Return) {
            self.advance()?;
            if self.is_punct(Punctuator::Semicolon)
                || self.is_punct(Punctuator::RightBrace)
                || self.at_eof()
                || self.token.line_terminator_before
            {
                self.consume_semi()?;
                return Ok(UiStmt::Return(None, Span::new(start, self.prev_end)));
            }
            let val = self.parse_expr_allow_in()?;
            self.consume_semi()?;
            return Ok(UiStmt::Return(Some(val), Span::new(start, self.prev_end)));
        }
        if self.is_kw(Keyword::If) {
            self.advance()?;
            self.expect_punct(Punctuator::LeftParen)?;
            let cond = self.parse_expr_allow_in()?;
            self.expect_punct(Punctuator::RightParen)?;
            let then_branch = Box::new(self.parse_stmt()?);
            let else_branch = if self.is_kw(Keyword::Else) {
                self.advance()?;
                Some(Box::new(self.parse_stmt()?))
            } else {
                None
            };
            return Ok(UiStmt::If {
                cond,
                then_branch,
                else_branch,
                span: Span::new(start, self.prev_end),
            });
        }
        if self.is_kw(Keyword::Switch) {
            self.advance()?;
            self.expect_punct(Punctuator::LeftParen)?;
            let disc = self.parse_expr_allow_in()?;
            self.expect_punct(Punctuator::RightParen)?;
            self.expect_punct(Punctuator::LeftBrace)?;
            let mut cases = Vec::new();
            while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
                let c_start = self.token.span.start;
                let test = if self.is_kw(Keyword::Case) {
                    self.advance()?;
                    let e = self.parse_expr_allow_in()?;
                    self.expect_punct(Punctuator::Colon)?;
                    Some(e)
                } else if self.is_kw(Keyword::Default) {
                    self.advance()?;
                    self.expect_punct(Punctuator::Colon)?;
                    None
                } else {
                    return Err(self.err_here("expected 'case' or 'default' in switch"));
                };
                let mut stmts = Vec::new();
                while !self.is_punct(Punctuator::RightBrace)
                    && !self.is_kw(Keyword::Case)
                    && !self.is_kw(Keyword::Default)
                    && !self.at_eof()
                {
                    if self.consume_punct(Punctuator::Semicolon)? {
                        continue;
                    }
                    stmts.push(self.parse_stmt()?);
                }
                cases.push(UiSwitchCase {
                    test,
                    stmts,
                    span: Span::new(c_start, self.prev_end),
                });
            }
            self.expect_punct(Punctuator::RightBrace)?;
            return Ok(UiStmt::Switch {
                disc,
                cases,
                span: Span::new(start, self.prev_end),
            });
        }
        if self.is_kw(Keyword::While) {
            self.advance()?;
            self.expect_punct(Punctuator::LeftParen)?;
            let cond = self.parse_expr_allow_in()?;
            self.expect_punct(Punctuator::RightParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(UiStmt::While {
                cond,
                body,
                span: Span::new(start, self.prev_end),
            });
        }
        if self.is_kw(Keyword::Do) {
            self.advance()?;
            let body = Box::new(self.parse_stmt()?);
            if !self.is_kw(Keyword::While) {
                return Err(self.err_here("expected 'while' after 'do' body"));
            }
            self.advance()?;
            self.expect_punct(Punctuator::LeftParen)?;
            let cond = self.parse_expr_allow_in()?;
            self.expect_punct(Punctuator::RightParen)?;
            self.consume_semi()?;
            return Ok(UiStmt::DoWhile {
                body,
                cond,
                span: Span::new(start, self.prev_end),
            });
        }
        if self.is_kw(Keyword::For) {
            return self.parse_for_stmt(start);
        }
        if self.is_kw(Keyword::Try) {
            self.advance()?;
            let try_block = self.parse_block_stmts()?;
            let mut catch_param = None;
            let mut catch_block = None;
            if self.is_kw(Keyword::Catch) {
                self.advance()?;
                if self.consume_punct(Punctuator::LeftParen)? {
                    let (p, _) = self.expect_ident_name()?;
                    if self.consume_punct(Punctuator::Colon)? {
                        let _ = self.parse_type()?;
                    }
                    self.expect_punct(Punctuator::RightParen)?;
                    catch_param = Some(p);
                }
                catch_block = Some(self.parse_block_stmts()?);
            }
            let finally_block = if self.is_kw(Keyword::Finally) {
                self.advance()?;
                Some(self.parse_block_stmts()?)
            } else {
                None
            };
            return Ok(UiStmt::Try {
                try_block,
                catch_param,
                catch_block,
                finally_block,
                span: Span::new(start, self.prev_end),
            });
        }
        if self.is_kw(Keyword::Break) {
            self.advance()?;
            let label = if !self.token.line_terminator_before
                && matches!(self.token.kind, TokenKind::Identifier(_))
            {
                Some(self.expect_ident_name()?.0)
            } else {
                None
            };
            self.consume_semi()?;
            return Ok(UiStmt::Break(label, Span::new(start, self.prev_end)));
        }
        if self.is_kw(Keyword::Continue) {
            self.advance()?;
            let label = if !self.token.line_terminator_before
                && matches!(self.token.kind, TokenKind::Identifier(_))
            {
                Some(self.expect_ident_name()?.0)
            } else {
                None
            };
            self.consume_semi()?;
            return Ok(UiStmt::Continue(label, Span::new(start, self.prev_end)));
        }
        if self.is_kw(Keyword::Throw) {
            self.advance()?;
            let expr = self.parse_expr_allow_in()?;
            self.consume_semi()?;
            return Ok(UiStmt::Throw(expr, Span::new(start, self.prev_end)));
        }

        // Labeled statement `label: stmt`
        if matches!(self.token.kind, TokenKind::Identifier(_))
            && self
                .peek_next()
                .is_some_and(|n| matches!(n.kind, TokenKind::Punctuator(Punctuator::Colon)))
        {
            self.advance()?;
            self.advance()?;
            return self.parse_stmt();
        }

        let expr = self.parse_expr_allow_in()?;
        self.consume_semi()?;
        Ok(UiStmt::Expr(expr, Span::new(start, self.prev_end)))
    }

    fn parse_for_stmt(&mut self, start: Position) -> Result<UiStmt, UiDiagnostic> {
        self.advance()?; // `for`
        let _ = self.is_kw(Keyword::Await) && {
            self.advance()?;
            true
        };
        self.expect_punct(Punctuator::LeftParen)?;

        if self.consume_punct(Punctuator::Semicolon)? {
            let cond = if self.is_punct(Punctuator::Semicolon) {
                None
            } else {
                Some(self.parse_expr_allow_in()?)
            };
            self.expect_punct(Punctuator::Semicolon)?;
            let update = if self.is_punct(Punctuator::RightParen) {
                None
            } else {
                Some(self.parse_expr_allow_in()?)
            };
            self.expect_punct(Punctuator::RightParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(UiStmt::For {
                init: None,
                cond,
                update,
                body,
                span: Span::new(start, self.prev_end),
            });
        }

        if self.is_kw(Keyword::Const) || self.is_kw(Keyword::Let) || self.is_kw(Keyword::Var) {
            let v_start = self.token.span.start;
            let kind = if self.is_kw(Keyword::Const) {
                VarDeclKind::Const
            } else if self.is_kw(Keyword::Let) {
                VarDeclKind::Let
            } else {
                VarDeclKind::Var
            };
            self.advance()?;
            let first_pat = self.parse_binding_pattern()?;
            if self.is_contextual("of") {
                self.advance()?;
                let iterable = self.parse_assign_allow_in()?;
                self.expect_punct(Punctuator::RightParen)?;
                let body = Box::new(self.parse_stmt()?);
                return Ok(UiStmt::ForOf {
                    kind,
                    binding: first_pat,
                    iterable,
                    body,
                    span: Span::new(start, self.prev_end),
                });
            }
            if self.is_kw(Keyword::In) {
                self.advance()?;
                let object = self.parse_expr_allow_in()?;
                self.expect_punct(Punctuator::RightParen)?;
                let body = Box::new(self.parse_stmt()?);
                let bname = match first_pat {
                    UiBindingPattern::Ident(n, _) => n,
                    _ => "_".to_owned(),
                };
                return Ok(UiStmt::ForIn {
                    binding: bname,
                    object,
                    body,
                    span: Span::new(start, self.prev_end),
                });
            }
            let ty = if self.consume_punct(Punctuator::Colon)? {
                Some(self.parse_type()?)
            } else {
                None
            };
            let prev_in = self.allow_in;
            self.allow_in = false;
            let first_init = if self.consume_punct(Punctuator::Equal)? {
                Some(self.parse_assign_expr()?)
            } else {
                None
            };
            let mut decls = vec![UiLocalBinding {
                pattern: first_pat,
                ty,
                init: first_init,
                span: Span::new(v_start, self.prev_end),
            }];
            while self.consume_punct(Punctuator::Comma)? {
                let d_start = self.token.span.start;
                let pat = self.parse_binding_pattern()?;
                let dty = if self.consume_punct(Punctuator::Colon)? {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                let dinit = if self.consume_punct(Punctuator::Equal)? {
                    Some(self.parse_assign_expr()?)
                } else {
                    None
                };
                decls.push(UiLocalBinding {
                    pattern: pat,
                    ty: dty,
                    init: dinit,
                    span: Span::new(d_start, self.prev_end),
                });
            }
            self.allow_in = prev_in;
            self.expect_punct(Punctuator::Semicolon)?;
            let cond = if self.is_punct(Punctuator::Semicolon) {
                None
            } else {
                Some(self.parse_expr_allow_in()?)
            };
            self.expect_punct(Punctuator::Semicolon)?;
            let update = if self.is_punct(Punctuator::RightParen) {
                None
            } else {
                Some(self.parse_expr_allow_in()?)
            };
            self.expect_punct(Punctuator::RightParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(UiStmt::For {
                init: Some(Box::new(UiForInit::Var {
                    kind,
                    decls,
                    span: Span::new(v_start, self.prev_end),
                })),
                cond,
                update,
                body,
                span: Span::new(start, self.prev_end),
            });
        }

        let prev_in = self.allow_in;
        self.allow_in = false;
        let head_expr = self.parse_expr()?;
        self.allow_in = prev_in;

        if self.is_kw(Keyword::In) {
            self.advance()?;
            let object = self.parse_expr_allow_in()?;
            self.expect_punct(Punctuator::RightParen)?;
            let body = Box::new(self.parse_stmt()?);
            let bname = match head_expr {
                UiExpr::Ident(n, _) => n,
                _ => "_".to_owned(),
            };
            return Ok(UiStmt::ForIn {
                binding: bname,
                object,
                body,
                span: Span::new(start, self.prev_end),
            });
        }
        if self.is_contextual("of") {
            self.advance()?;
            let iterable = self.parse_assign_allow_in()?;
            self.expect_punct(Punctuator::RightParen)?;
            let body = Box::new(self.parse_stmt()?);
            let pat = match head_expr {
                UiExpr::Ident(n, sp) => UiBindingPattern::Ident(n, sp),
                other => UiBindingPattern::Ident("_".to_owned(), other.span()),
            };
            return Ok(UiStmt::ForOf {
                kind: VarDeclKind::Let,
                binding: pat,
                iterable,
                body,
                span: Span::new(start, self.prev_end),
            });
        }

        self.expect_punct(Punctuator::Semicolon)?;
        let cond = if self.is_punct(Punctuator::Semicolon) {
            None
        } else {
            Some(self.parse_expr_allow_in()?)
        };
        self.expect_punct(Punctuator::Semicolon)?;
        let update = if self.is_punct(Punctuator::RightParen) {
            None
        } else {
            Some(self.parse_expr_allow_in()?)
        };
        self.expect_punct(Punctuator::RightParen)?;
        let body = Box::new(self.parse_stmt()?);
        Ok(UiStmt::For {
            init: Some(Box::new(UiForInit::Expr(head_expr))),
            cond,
            update,
            body,
            span: Span::new(start, self.prev_end),
        })
    }

    // ---- Expressions ----

    fn parse_expr_allow_in(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let prev = self.allow_in;
        self.allow_in = true;
        let res = self.parse_expr();
        self.allow_in = prev;
        res
    }

    fn parse_assign_allow_in(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let prev = self.allow_in;
        self.allow_in = true;
        let res = self.parse_assign_expr();
        self.allow_in = prev;
        res
    }

    fn parse_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        let first = self.parse_assign_expr()?;
        if !self.is_punct(Punctuator::Comma) {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.consume_punct(Punctuator::Comma)? {
            items.push(self.parse_assign_expr()?);
        }
        Ok(UiExpr::Seq(items, Span::new(start, self.prev_end)))
    }

    fn parse_assign_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        // Check for arrow functions before conditional expression!
        if let Some(is_async) = self.arrow_fn_ahead() {
            return self.parse_arrow_fn(is_async);
        }

        let start = self.token.span.start;
        let lhs = self.parse_cond_expr()?;
        let assign_op = match self.token.kind {
            TokenKind::Punctuator(Punctuator::Equal) => Some(AssignOp::Assign),
            TokenKind::Punctuator(Punctuator::PlusAssign) => Some(AssignOp::Add),
            TokenKind::Punctuator(Punctuator::MinusAssign) => Some(AssignOp::Sub),
            TokenKind::Punctuator(Punctuator::MultiplyAssign) => Some(AssignOp::Mul),
            TokenKind::Punctuator(Punctuator::DivideAssign) => Some(AssignOp::Div),
            TokenKind::Punctuator(Punctuator::RemainderAssign) => Some(AssignOp::Rem),
            TokenKind::Punctuator(Punctuator::ExponentAssign) => Some(AssignOp::Exp),
            TokenKind::Punctuator(Punctuator::ShiftLeftAssign) => Some(AssignOp::Shl),
            TokenKind::Punctuator(Punctuator::ShiftRightAssign) => Some(AssignOp::Shr),
            TokenKind::Punctuator(Punctuator::UnsignedShiftRightAssign) => Some(AssignOp::UShr),
            TokenKind::Punctuator(Punctuator::BitAndAssign) => Some(AssignOp::BitAnd),
            TokenKind::Punctuator(Punctuator::BitOrAssign) => Some(AssignOp::BitOr),
            TokenKind::Punctuator(Punctuator::BitXorAssign) => Some(AssignOp::BitXor),
            TokenKind::Punctuator(Punctuator::LogicalAndAssign) => Some(AssignOp::And),
            TokenKind::Punctuator(Punctuator::LogicalOrAssign) => Some(AssignOp::Or),
            TokenKind::Punctuator(Punctuator::NullishAssign) => Some(AssignOp::Nullish),
            _ => None,
        };
        if let Some(op) = assign_op {
            self.advance()?;
            let rhs = self.parse_assign_expr()?;
            return Ok(UiExpr::Assign {
                op,
                target: Box::new(lhs),
                value: Box::new(rhs),
                span: Span::new(start, self.prev_end),
            });
        }
        Ok(lhs)
    }

    fn arrow_fn_ahead(&self) -> Option<bool> {
        // 1. `ident => ...` or `async ident => ...`
        let mut clone = self.lexer.clone();
        clone.seek(self.token.span.start);
        let Ok(first) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return None;
        };
        let (is_async, head) = if matches!(&first.kind, TokenKind::Identifier(id) if !id.has_escape && id.raw == "async")
        {
            let Ok(next) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return None;
            };
            if next.line_terminator_before {
                return None;
            }
            if matches!(next.kind, TokenKind::Punctuator(Punctuator::Arrow)) {
                return Some(false); // `async => ...` where `async` is parameter name!
            }
            (true, next)
        } else {
            (false, first)
        };

        match &head.kind {
            TokenKind::Identifier(_) => {
                let Ok(after) = clone.next_token_with_goal(LexicalGoal::Div) else {
                    return None;
                };
                if !after.line_terminator_before
                    && matches!(after.kind, TokenKind::Punctuator(Punctuator::Arrow))
                {
                    return Some(is_async);
                }
                None
            }
            TokenKind::Punctuator(Punctuator::LeftParen) => {
                self.scan_parens_to_arrow(&mut clone).then_some(is_async)
            }
            TokenKind::Punctuator(Punctuator::Less) => {
                let Ok(t1) = clone.next_token_with_goal(LexicalGoal::Div) else {
                    return None;
                };
                if self.is_tsx && matches!(t1.kind, TokenKind::Punctuator(Punctuator::Greater)) {
                    return None;
                }
                let tag_name = match &t1.kind {
                    TokenKind::Identifier(id) => Some(id.raw),
                    _ => None,
                };
                let mut angle = 1i32;
                let mut tok_count = 0usize;
                if matches!(t1.kind, TokenKind::Punctuator(Punctuator::Greater)) {
                    angle = 0;
                } else if matches!(t1.kind, TokenKind::Punctuator(Punctuator::Less)) {
                    angle += 1;
                }
                while angle > 0 {
                    tok_count += 1;
                    if tok_count > 256 {
                        return None;
                    }
                    let Ok(t) = clone.next_token_with_goal(LexicalGoal::Div) else {
                        return None;
                    };
                    match t.kind {
                        TokenKind::Punctuator(Punctuator::Less) => angle += 1,
                        TokenKind::Punctuator(Punctuator::Greater) => angle -= 1,
                        TokenKind::Punctuator(Punctuator::ShiftRight) if angle >= 2 => angle -= 2,
                        TokenKind::Eof => return None,
                        _ => {}
                    }
                }
                if self.is_tsx
                    && tok_count == 1
                    && let Some(tag) = tag_name
                {
                    let close_pat = format!("</{tag}>");
                    if self.source[head.span.end.byte_offset..].contains(&close_pat) {
                        return None;
                    }
                }
                let Ok(lp) = clone.next_token_with_goal(LexicalGoal::Div) else {
                    return None;
                };
                if !matches!(lp.kind, TokenKind::Punctuator(Punctuator::LeftParen)) {
                    return None;
                }
                self.scan_parens_to_arrow(&mut clone).then_some(is_async)
            }
            _ => None,
        }
    }

    /// Given `clone` positioned immediately AFTER `(`, returns true iff matching `)` is followed
    /// by `=>` or `: ReturnType =>` on the same line.
    fn scan_parens_to_arrow(&self, clone: &mut Lexer<'a>) -> bool {
        let mut depth = 1i32;
        let mut steps = 0usize;
        while depth > 0 {
            steps += 1;
            if steps > 1024 {
                return false;
            }
            let Ok(t) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            match t.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => depth += 1,
                TokenKind::Punctuator(Punctuator::RightParen) => depth -= 1,
                TokenKind::Eof => return false,
                _ => {}
            }
        }
        let Ok(after) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return false;
        };
        if matches!(after.kind, TokenKind::Punctuator(Punctuator::Arrow)) {
            return !after.line_terminator_before;
        }
        if !matches!(after.kind, TokenKind::Punctuator(Punctuator::Colon)) {
            return false;
        }
        let mut p_depth = 0i32;
        let mut b_depth = 0i32;
        let mut k_depth = 0i32;
        let mut a_depth = 0i32;
        let mut saw_tok = false;
        for _ in 0..256 {
            let Ok(t) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            if p_depth == 0 && b_depth == 0 && k_depth == 0 && a_depth == 0 {
                if matches!(t.kind, TokenKind::Punctuator(Punctuator::Arrow)) {
                    return saw_tok && !t.line_terminator_before;
                }
                if matches!(
                    t.kind,
                    TokenKind::Punctuator(
                        Punctuator::Semicolon | Punctuator::Equal | Punctuator::Comma
                    ) | TokenKind::Eof
                ) {
                    return false;
                }
            }
            saw_tok = true;
            match t.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => p_depth += 1,
                TokenKind::Punctuator(Punctuator::RightParen) => {
                    if p_depth == 0 {
                        return false;
                    }
                    p_depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::LeftBrace) => b_depth += 1,
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    if b_depth == 0 {
                        return false;
                    }
                    b_depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::LeftBracket) => k_depth += 1,
                TokenKind::Punctuator(Punctuator::RightBracket) => {
                    if k_depth == 0 {
                        return false;
                    }
                    k_depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::Less) if p_depth == 0 && b_depth == 0 => {
                    a_depth += 1;
                }
                TokenKind::Punctuator(Punctuator::Greater)
                    if p_depth == 0 && b_depth == 0 && a_depth > 0 =>
                {
                    a_depth -= 1;
                }
                TokenKind::Punctuator(Punctuator::ShiftRight)
                    if p_depth == 0 && b_depth == 0 && a_depth >= 2 =>
                {
                    a_depth -= 2;
                }
                TokenKind::Eof => return false,
                _ => {}
            }
        }
        false
    }

    fn parse_arrow_fn(&mut self, is_async: bool) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        if is_async {
            self.advance()?; // `async`
        }
        let type_params = if self.is_punct(Punctuator::Less) {
            self.parse_type_params()?
        } else {
            Vec::new()
        };
        let (params, ret_ty) = if self.is_punct(Punctuator::LeftParen) {
            let p = self.parse_param_list()?;
            let r = if self.consume_punct(Punctuator::Colon)? {
                Some(self.parse_type()?)
            } else {
                None
            };
            (p, r)
        } else {
            let (name, sp) = self.expect_ident_name()?;
            (
                vec![UiParam {
                    pattern: UiBindingPattern::Ident(name, sp),
                    ty: None,
                    optional: false,
                    is_rest: false,
                    default: None,
                    span: sp,
                }],
                None,
            )
        };
        self.expect_punct(Punctuator::Arrow)?;
        let body = if self.is_punct(Punctuator::LeftBrace) {
            UiArrowBody::Block(self.parse_block_stmts()?)
        } else {
            UiArrowBody::Expr(Box::new(self.parse_assign_expr()?))
        };
        Ok(UiExpr::Arrow {
            is_async,
            type_params,
            params,
            ret_ty,
            body,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_cond_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        let cond = self.parse_binary_expr(1)?;
        if self.consume_punct(Punctuator::Question)? {
            let then_expr = self.parse_assign_allow_in()?;
            self.expect_punct(Punctuator::Colon)?;
            let else_expr = self.parse_assign_expr()?;
            return Ok(UiExpr::Cond {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
                span: Span::new(start, self.prev_end),
            });
        }
        Ok(cond)
    }

    fn binary_prec(&self) -> Option<(u8, BinaryOp, bool)> {
        let (p, op) = match &self.token.kind {
            TokenKind::Punctuator(Punctuator::NullishCoalesce) => (1, BinaryOp::Nullish),
            TokenKind::Punctuator(Punctuator::LogicalOr) => (2, BinaryOp::Or),
            TokenKind::Punctuator(Punctuator::LogicalAnd) => (3, BinaryOp::And),
            TokenKind::Punctuator(Punctuator::BitOr) => (4, BinaryOp::BitOr),
            TokenKind::Punctuator(Punctuator::BitXor) => (5, BinaryOp::BitXor),
            TokenKind::Punctuator(Punctuator::BitAnd) => (6, BinaryOp::BitAnd),
            TokenKind::Punctuator(Punctuator::EqualEqual) => (7, BinaryOp::Eq),
            TokenKind::Punctuator(Punctuator::NotEqual) => (7, BinaryOp::Neq),
            TokenKind::Punctuator(Punctuator::StrictEqual) => (7, BinaryOp::StrictEq),
            TokenKind::Punctuator(Punctuator::StrictNotEqual) => (7, BinaryOp::StrictNeq),
            TokenKind::Punctuator(Punctuator::Less) => (8, BinaryOp::Lt),
            TokenKind::Punctuator(Punctuator::LessEqual) => (8, BinaryOp::Lte),
            TokenKind::Punctuator(Punctuator::Greater) => (8, BinaryOp::Gt),
            TokenKind::Punctuator(Punctuator::GreaterEqual) => (8, BinaryOp::Gte),
            TokenKind::Keyword(Keyword::Instanceof) => (8, BinaryOp::Instanceof),
            TokenKind::Keyword(Keyword::In) if self.allow_in => (8, BinaryOp::In),
            TokenKind::Punctuator(Punctuator::ShiftLeft) => (9, BinaryOp::Shl),
            TokenKind::Punctuator(Punctuator::ShiftRight) => (9, BinaryOp::Shr),
            TokenKind::Punctuator(Punctuator::UnsignedShiftRight) => (9, BinaryOp::UShr),
            TokenKind::Punctuator(Punctuator::Plus) => (10, BinaryOp::Add),
            TokenKind::Punctuator(Punctuator::Minus) => (10, BinaryOp::Sub),
            TokenKind::Punctuator(Punctuator::Multiply) => (11, BinaryOp::Mul),
            TokenKind::Punctuator(Punctuator::Divide) => (11, BinaryOp::Div),
            TokenKind::Punctuator(Punctuator::Remainder) => (11, BinaryOp::Rem),
            TokenKind::Punctuator(Punctuator::Exponent) => return Some((12, BinaryOp::Exp, true)),
            _ => return None,
        };
        Some((p, op, false))
    }

    fn parse_binary_expr(&mut self, min_prec: u8) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        let mut left = self.parse_unary_expr()?;
        loop {
            if min_prec <= 8
                && !self.token.line_terminator_before
                && (self.is_contextual("as") || self.is_contextual("satisfies"))
            {
                let is_as = self.is_contextual("as");
                self.advance()?;
                if is_as && self.is_kw(Keyword::Const) {
                    self.advance()?;
                    left = UiExpr::TypeAs {
                        expr: Box::new(left),
                        is_const: true,
                        ty: None,
                        span: Span::new(start, self.prev_end),
                    };
                } else {
                    let ty = self.parse_type()?;
                    left = UiExpr::TypeAs {
                        expr: Box::new(left),
                        is_const: false,
                        ty: Some(ty),
                        span: Span::new(start, self.prev_end),
                    };
                }
                continue;
            }
            let Some((prec, op, right_assoc)) = self.binary_prec() else {
                break;
            };
            if prec < min_prec {
                break;
            }
            self.advance()?;
            let next_min = if right_assoc { prec } else { prec + 1 };
            let right = self.parse_binary_expr(next_min)?;
            left = UiExpr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span: Span::new(start, self.prev_end),
            };
        }
        Ok(left)
    }

    fn parse_unary_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        if self.consume_punct(Punctuator::Increment)? {
            let expr = self.parse_unary_expr()?;
            return Ok(UiExpr::Update {
                op: UpdateOp::Inc,
                prefix: true,
                expr: Box::new(expr),
                span: Span::new(start, self.prev_end),
            });
        }
        if self.consume_punct(Punctuator::Decrement)? {
            let expr = self.parse_unary_expr()?;
            return Ok(UiExpr::Update {
                op: UpdateOp::Dec,
                prefix: true,
                expr: Box::new(expr),
                span: Span::new(start, self.prev_end),
            });
        }
        let unary = match &self.token.kind {
            TokenKind::Punctuator(Punctuator::Plus) => Some(UnaryOp::Plus),
            TokenKind::Punctuator(Punctuator::Minus) => Some(UnaryOp::Minus),
            TokenKind::Punctuator(Punctuator::Not) => Some(UnaryOp::Not),
            TokenKind::Punctuator(Punctuator::BitNot) => Some(UnaryOp::BitNot),
            TokenKind::Keyword(Keyword::Typeof) => Some(UnaryOp::Typeof),
            TokenKind::Keyword(Keyword::Void) => Some(UnaryOp::Void),
            TokenKind::Keyword(Keyword::Delete) => Some(UnaryOp::Delete),
            TokenKind::Keyword(Keyword::Await) => Some(UnaryOp::Await),
            TokenKind::Identifier(id) if !id.has_escape && id.raw == "await" => {
                // `await` inside a non-async function (`tx(...)` -> PUI211!)
                let next_is_operand = self.peek_next().is_some_and(|n| {
                    !n.line_terminator_before
                        && !matches!(
                            n.kind,
                            TokenKind::Punctuator(
                                Punctuator::Semicolon
                                    | Punctuator::Comma
                                    | Punctuator::RightParen
                                    | Punctuator::RightBrace
                                    | Punctuator::RightBracket
                                    | Punctuator::Colon
                            )
                        )
                });
                if next_is_operand {
                    Some(UnaryOp::Await)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(op) = unary {
            self.advance()?;
            let expr = self.parse_unary_expr()?;
            return Ok(UiExpr::Unary {
                op,
                expr: Box::new(expr),
                span: Span::new(start, self.prev_end),
            });
        }
        self.parse_postfix_expr()
    }

    fn parse_postfix_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        let mut expr = self.parse_lhs_expr()?;
        if !self.token.line_terminator_before {
            if self.consume_punct(Punctuator::Increment)? {
                expr = UiExpr::Update {
                    op: UpdateOp::Inc,
                    prefix: false,
                    expr: Box::new(expr),
                    span: Span::new(start, self.prev_end),
                };
            } else if self.consume_punct(Punctuator::Decrement)? {
                expr = UiExpr::Update {
                    op: UpdateOp::Dec,
                    prefix: false,
                    expr: Box::new(expr),
                    span: Span::new(start, self.prev_end),
                };
            }
        }
        Ok(expr)
    }

    fn parse_lhs_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        let mut expr = self.parse_primary_expr()?;
        loop {
            if self.consume_punct(Punctuator::OptionalChain)? {
                if self.consume_punct(Punctuator::LeftBracket)? {
                    let idx = self.parse_expr_allow_in()?;
                    self.expect_punct(Punctuator::RightBracket)?;
                    expr = UiExpr::Index {
                        object: Box::new(expr),
                        index: Box::new(idx),
                        optional: true,
                        span: Span::new(start, self.prev_end),
                    };
                    continue;
                }
                if self.is_punct(Punctuator::LeftParen) {
                    let args = self.parse_call_args()?;
                    expr = UiExpr::Call {
                        callee: Box::new(expr),
                        type_args: Vec::new(),
                        args,
                        optional: true,
                        span: Span::new(start, self.prev_end),
                    };
                    continue;
                }
                let (prop, _) = self.expect_ident_or_kw_name()?;
                expr = UiExpr::Member {
                    object: Box::new(expr),
                    prop,
                    optional: true,
                    span: Span::new(start, self.prev_end),
                };
                continue;
            }
            if self.consume_punct(Punctuator::Dot)? {
                let (prop, _) = self.expect_ident_or_kw_name()?;
                expr = UiExpr::Member {
                    object: Box::new(expr),
                    prop,
                    optional: false,
                    span: Span::new(start, self.prev_end),
                };
                continue;
            }
            if self.consume_punct(Punctuator::LeftBracket)? {
                let idx = self.parse_expr_allow_in()?;
                self.expect_punct(Punctuator::RightBracket)?;
                expr = UiExpr::Index {
                    object: Box::new(expr),
                    index: Box::new(idx),
                    optional: false,
                    span: Span::new(start, self.prev_end),
                };
                continue;
            }
            if !self.token.line_terminator_before && self.consume_punct(Punctuator::Not)? {
                expr = UiExpr::NonNull(Box::new(expr), Span::new(start, self.prev_end));
                continue;
            }
            if self.is_punct(Punctuator::Less) && self.call_type_args_ahead() {
                let (type_args, _) = self.parse_type_args()?;
                if self.is_punct(Punctuator::LeftParen) {
                    let args = self.parse_call_args()?;
                    expr = UiExpr::Call {
                        callee: Box::new(expr),
                        type_args,
                        args,
                        optional: false,
                        span: Span::new(start, self.prev_end),
                    };
                    continue;
                }
            }
            if self.is_punct(Punctuator::LeftParen) {
                let args = self.parse_call_args()?;
                expr = UiExpr::Call {
                    callee: Box::new(expr),
                    type_args: Vec::new(),
                    args,
                    optional: false,
                    span: Span::new(start, self.prev_end),
                };
                continue;
            }
            break;
        }
        Ok(expr)
    }

    fn call_type_args_ahead(&self) -> bool {
        let mut clone = self.lexer.clone();
        clone.seek(self.token.span.start);
        let Ok(first) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return false;
        };
        if !matches!(first.kind, TokenKind::Punctuator(Punctuator::Less)) {
            return false;
        }
        let mut angle = 1i32;
        let mut paren = 0i32;
        for _ in 0..256 {
            if angle == 0 {
                break;
            }
            let Ok(tok) = clone.next_token_with_goal(LexicalGoal::Div) else {
                return false;
            };
            match tok.kind {
                TokenKind::Punctuator(Punctuator::Less) if paren == 0 => angle += 1,
                TokenKind::Punctuator(Punctuator::Greater) if paren == 0 => angle -= 1,
                TokenKind::Punctuator(Punctuator::ShiftRight) if paren == 0 && angle >= 2 => {
                    angle -= 2;
                }
                TokenKind::Punctuator(Punctuator::UnsignedShiftRight)
                    if paren == 0 && angle >= 3 =>
                {
                    angle -= 3;
                }
                TokenKind::Punctuator(
                    Punctuator::LeftParen | Punctuator::LeftBracket | Punctuator::LeftBrace,
                ) => paren += 1,
                TokenKind::Punctuator(
                    Punctuator::RightParen | Punctuator::RightBracket | Punctuator::RightBrace,
                ) => {
                    if paren == 0 {
                        return false;
                    }
                    paren -= 1;
                }
                TokenKind::Punctuator(
                    Punctuator::LogicalAnd
                    | Punctuator::LogicalOr
                    | Punctuator::Semicolon
                    | Punctuator::Plus
                    | Punctuator::Minus
                    | Punctuator::EqualEqual
                    | Punctuator::StrictEqual
                    | Punctuator::NotEqual
                    | Punctuator::StrictNotEqual,
                ) if paren == 0 => return false,
                TokenKind::Eof => return false,
                _ => {}
            }
        }
        if angle != 0 {
            return false;
        }
        let Ok(after) = clone.next_token_with_goal(LexicalGoal::Div) else {
            return false;
        };
        matches!(after.kind, TokenKind::Punctuator(Punctuator::LeftParen))
    }

    fn parse_call_args(&mut self) -> Result<Vec<UiCallArg>, UiDiagnostic> {
        self.expect_punct(Punctuator::LeftParen)?;
        let mut args = Vec::new();
        while !self.is_punct(Punctuator::RightParen) && !self.at_eof() {
            let a_start = self.token.span.start;
            if self.consume_punct(Punctuator::Ellipsis)? {
                let e = self.parse_assign_allow_in()?;
                args.push(UiCallArg::Spread(e, Span::new(a_start, self.prev_end)));
            } else {
                args.push(UiCallArg::Expr(self.parse_assign_allow_in()?));
            }
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_punct(Punctuator::RightParen)?;
        Ok(args)
    }

    fn parse_primary_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        self.relex_regexp_if_slash()?;
        let sp = self.token.span;
        match &self.token.kind {
            TokenKind::Keyword(Keyword::Null) => {
                self.advance()?;
                Ok(UiExpr::Null(sp))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.advance()?;
                Ok(UiExpr::Bool(true, sp))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.advance()?;
                Ok(UiExpr::Bool(false, sp))
            }
            TokenKind::Keyword(Keyword::This) => {
                self.advance()?;
                Ok(UiExpr::This(sp))
            }
            TokenKind::Number(num) => {
                let raw = num.raw.replace('_', "");
                let val = match parse_number(num).map_err(|m| self.err_here(m))? {
                    PrimitiveValue::Int(i) => f64::from(i),
                    PrimitiveValue::Float(f) => f,
                    _ => 0.0,
                };
                self.advance()?;
                Ok(UiExpr::Number(val, raw, sp))
            }
            TokenKind::String(_) => {
                let s = self.decode_str_token(sp)?;
                self.advance()?;
                Ok(UiExpr::String(s, sp))
            }
            TokenKind::RegExp(rx) => {
                let pattern = rx.pattern.to_owned();
                let flags = rx.flags.to_owned();
                self.advance()?;
                Ok(UiExpr::RegExp {
                    pattern,
                    flags,
                    span: sp,
                })
            }
            TokenKind::Template(part) => {
                let p_copy = *part;
                let head = self.decode_tpl_part(&p_copy, sp)?;
                self.advance()?;
                if p_copy.kind == TemplatePartKind::NoSubstitution {
                    return Ok(UiExpr::Template {
                        head,
                        parts: Vec::new(),
                        span: sp,
                    });
                }
                let mut parts = Vec::new();
                loop {
                    let expr = self.parse_expr_allow_in()?;
                    if !self.is_punct(Punctuator::RightBrace) {
                        return Err(self.err_here("expected '}' in template literal"));
                    }
                    self.advance_with_goal(LexicalGoal::TemplateContinuation)?;
                    let seg_sp = self.token.span;
                    match &self.token.kind {
                        TokenKind::Template(tp) if tp.kind == TemplatePartKind::Middle => {
                            let tp_copy = *tp;
                            let text = self.decode_tpl_part(&tp_copy, seg_sp)?;
                            self.advance()?;
                            parts.push((expr, text));
                        }
                        TokenKind::Template(tp) if tp.kind == TemplatePartKind::Tail => {
                            let tp_copy = *tp;
                            let text = self.decode_tpl_part(&tp_copy, seg_sp)?;
                            let end = seg_sp.end;
                            self.advance()?;
                            parts.push((expr, text));
                            return Ok(UiExpr::Template {
                                head,
                                parts,
                                span: Span::new(sp.start, end),
                            });
                        }
                        _ => return Err(self.err_here("malformed template continuation")),
                    }
                }
            }
            TokenKind::Punctuator(Punctuator::LeftParen) => {
                self.advance()?;
                let inner = self.parse_expr_allow_in()?;
                self.expect_punct(Punctuator::RightParen)?;
                Ok(UiExpr::Paren(
                    Box::new(inner),
                    Span::new(sp.start, self.prev_end),
                ))
            }
            TokenKind::Punctuator(Punctuator::LeftBracket) => {
                self.advance()?;
                let mut elems = Vec::new();
                while !self.is_punct(Punctuator::RightBracket) && !self.at_eof() {
                    if self.consume_punct(Punctuator::Comma)? {
                        elems.push(UiArrayElem::Hole);
                        continue;
                    }
                    let e_start = self.token.span.start;
                    if self.consume_punct(Punctuator::Ellipsis)? {
                        let e = self.parse_assign_allow_in()?;
                        elems.push(UiArrayElem::Spread(e, Span::new(e_start, self.prev_end)));
                    } else {
                        elems.push(UiArrayElem::Expr(self.parse_assign_allow_in()?));
                    }
                    if !self.consume_punct(Punctuator::Comma)? {
                        break;
                    }
                }
                self.expect_punct(Punctuator::RightBracket)?;
                Ok(UiExpr::Array(elems, Span::new(sp.start, self.prev_end)))
            }
            TokenKind::Punctuator(Punctuator::LeftBrace) => self.parse_object_expr(),
            TokenKind::Punctuator(Punctuator::Less) if self.is_tsx => {
                let (node, end_pos) = self.parse_jsx_node()?;
                self.seek_div(end_pos)?;
                Ok(UiExpr::Jsx(Box::new(node)))
            }
            TokenKind::Keyword(Keyword::New) => {
                self.advance()?;
                let mut callee = self.parse_primary_expr()?;
                while self.consume_punct(Punctuator::Dot)? {
                    let (prop, _) = self.expect_ident_or_kw_name()?;
                    let c_start = callee.span().start;
                    callee = UiExpr::Member {
                        object: Box::new(callee),
                        prop,
                        optional: false,
                        span: Span::new(c_start, self.prev_end),
                    };
                }
                let type_args = if self.is_punct(Punctuator::Less) && self.call_type_args_ahead() {
                    self.parse_type_args()?.0
                } else {
                    Vec::new()
                };
                let args = if self.is_punct(Punctuator::LeftParen) {
                    self.parse_call_args()?
                } else {
                    Vec::new()
                };
                Ok(UiExpr::New {
                    callee: Box::new(callee),
                    type_args,
                    args,
                    span: Span::new(sp.start, self.prev_end),
                })
            }
            TokenKind::Keyword(Keyword::Import) => {
                self.advance()?;
                if self.consume_punct(Punctuator::Dot)? {
                    let _ = self.expect_ident_or_kw_name()?;
                    return Ok(UiExpr::Ident(
                        "import.meta".to_owned(),
                        Span::new(sp.start, self.prev_end),
                    ));
                }
                self.expect_punct(Punctuator::LeftParen)?;
                let arg = self.parse_assign_allow_in()?;
                let _ = self.consume_punct(Punctuator::Comma)?;
                if !self.is_punct(Punctuator::RightParen) {
                    let _ = self.parse_assign_allow_in()?;
                }
                self.expect_punct(Punctuator::RightParen)?;
                Ok(UiExpr::DynamicImport {
                    arg: Box::new(arg),
                    span: Span::new(sp.start, self.prev_end),
                })
            }
            TokenKind::Keyword(Keyword::Function) => self.parse_fn_expr(false, sp.start),
            TokenKind::Identifier(_) if self.async_fn_ahead() => {
                self.advance()?;
                self.parse_fn_expr(true, sp.start)
            }
            TokenKind::Identifier(id) => {
                let text = self.ident_text(id);
                self.advance()?;
                if text == "undefined" {
                    Ok(UiExpr::Undefined(sp))
                } else {
                    Ok(UiExpr::Ident(text, sp))
                }
            }
            _ => Err(self.err_here("unexpected token in expression")),
        }
    }

    fn parse_fn_expr(&mut self, is_async: bool, start: Position) -> Result<UiExpr, UiDiagnostic> {
        self.advance()?; // `function`
        let is_generator = self.consume_punct(Punctuator::Multiply)?;
        let name = if matches!(self.token.kind, TokenKind::Identifier(_)) {
            Some(self.expect_ident_name()?.0)
        } else {
            None
        };
        if self.is_punct(Punctuator::Less) {
            let _ = self.parse_type_params()?;
        }
        let params = self.parse_param_list()?;
        let ret_ty = if self.consume_punct(Punctuator::Colon)? {
            Some(self.parse_type()?)
        } else {
            None
        };
        let body = self.parse_block_stmts()?;
        Ok(UiExpr::FnExpr {
            name,
            is_async,
            is_generator,
            params,
            ret_ty,
            body,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_object_expr(&mut self) -> Result<UiExpr, UiDiagnostic> {
        let start = self.token.span.start;
        self.expect_punct(Punctuator::LeftBrace)?;
        let mut props = Vec::new();
        while !self.is_punct(Punctuator::RightBrace) && !self.at_eof() {
            let p_start = self.token.span.start;
            if self.consume_punct(Punctuator::Ellipsis)? {
                let expr = self.parse_assign_allow_in()?;
                props.push(UiObjProp::Spread {
                    expr,
                    span: Span::new(p_start, self.prev_end),
                });
            } else {
                let (key, key_span, can_shorthand) = match &self.token.kind {
                    TokenKind::String(_) => {
                        let s = self.decode_str_token(self.token.span)?;
                        let sp = self.token.span;
                        self.advance()?;
                        (s, sp, false)
                    }
                    TokenKind::Number(num) => {
                        let s = num.raw.replace('_', "");
                        let sp = self.token.span;
                        self.advance()?;
                        (s, sp, false)
                    }
                    TokenKind::Identifier(_) => {
                        let (n, sp) = self.expect_ident_name()?;
                        (n, sp, true)
                    }
                    _ => {
                        let (n, sp) = self.expect_ident_or_kw_name()?;
                        (n, sp, false)
                    }
                };
                if self.is_punct(Punctuator::Less) || self.is_punct(Punctuator::LeftParen) {
                    if self.is_punct(Punctuator::Less) {
                        let _ = self.parse_type_params()?;
                    }
                    let params = self.parse_param_list()?;
                    if self.consume_punct(Punctuator::Colon)? {
                        let _ = self.parse_type()?;
                    }
                    let body = self.parse_block_stmts()?;
                    props.push(UiObjProp::Method {
                        name: key,
                        params,
                        body,
                        span: Span::new(p_start, self.prev_end),
                    });
                } else if self.consume_punct(Punctuator::Colon)? {
                    let value = self.parse_assign_allow_in()?;
                    props.push(UiObjProp::KeyVal {
                        key,
                        key_span,
                        value,
                        shorthand: false,
                        span: Span::new(p_start, self.prev_end),
                    });
                } else if can_shorthand {
                    props.push(UiObjProp::KeyVal {
                        value: UiExpr::Ident(key.clone(), key_span),
                        key,
                        key_span,
                        shorthand: true,
                        span: key_span,
                    });
                } else {
                    return Err(self.err_here("expected ':' in object literal"));
                }
            }
            if !self.consume_punct(Punctuator::Comma)? {
                break;
            }
        }
        self.expect_punct(Punctuator::RightBrace)?;
        Ok(UiExpr::Object(props, Span::new(start, self.prev_end)))
    }

    // ---- JSX View Description Builder ----

    fn parse_jsx_node(&mut self) -> Result<(UiJsxNode, Position), UiDiagnostic> {
        let open_start = self.token.span.start;
        self.expect_punct(Punctuator::Less)?;

        // Fragment `<>...</>`
        if self.is_punct(Punctuator::Greater) {
            let gt_end = self.token.span.end;
            let (children, end_pos) = self.parse_jsx_children(None, gt_end)?;
            return Ok((
                UiJsxNode {
                    tag: None,
                    type_args: Vec::new(),
                    attrs: Vec::new(),
                    children,
                    self_closing: false,
                    span: Span::new(open_start, end_pos),
                },
                end_pos,
            ));
        }

        let (tag_name, _) = self.parse_jsx_elem_name()?;
        let type_args = if self.is_punct(Punctuator::Less) {
            self.parse_type_args()?.0
        } else {
            Vec::new()
        };

        let mut attrs = Vec::new();
        while !self.is_punct(Punctuator::Greater)
            && !self.is_punct(Punctuator::Divide)
            && !self.at_eof()
        {
            if self.is_punct(Punctuator::LeftBrace) {
                let a_start = self.token.span.start;
                self.advance()?;
                self.expect_punct(Punctuator::Ellipsis)?;
                let expr = self.parse_assign_allow_in()?;
                let a_end = self.token.span.end;
                self.expect_punct(Punctuator::RightBrace)?;
                attrs.push(UiJsxAttr::Spread {
                    expr,
                    span: Span::new(a_start, a_end),
                });
                continue;
            }
            let (attr_name, name_span) = self.parse_jsx_attr_name()?;
            if self.consume_punct(Punctuator::Equal)? {
                let val_start = self.token.span.start;
                let first_byte = self.source.as_bytes().get(val_start.byte_offset).copied();
                if matches!(first_byte, Some(b'"' | b'\'')) {
                    let (decoded, str_span) = scan_jsx_string_attr(self.source, val_start)
                        .map_err(|_| self.err_here("unterminated JSX string attribute"))?;
                    self.seek_div(str_span.end)?;
                    attrs.push(UiJsxAttr::Named {
                        name: attr_name,
                        name_span,
                        value: UiJsxAttrValue::String(decoded, str_span),
                        span: Span::new(name_span.start, str_span.end),
                    });
                } else if self.is_punct(Punctuator::LeftBrace) {
                    let b_start = self.token.span.start;
                    self.advance()?;
                    let expr = self.parse_assign_allow_in()?;
                    let b_end = self.token.span.end;
                    self.expect_punct(Punctuator::RightBrace)?;
                    attrs.push(UiJsxAttr::Named {
                        name: attr_name,
                        name_span,
                        value: UiJsxAttrValue::Expr(expr, Span::new(b_start, b_end)),
                        span: Span::new(name_span.start, b_end),
                    });
                } else if self.is_punct(Punctuator::Less) {
                    let (child, child_end) = self.parse_jsx_node()?;
                    self.seek_div(child_end)?;
                    attrs.push(UiJsxAttr::Named {
                        name: attr_name,
                        name_span,
                        value: UiJsxAttrValue::Jsx(Box::new(child)),
                        span: Span::new(name_span.start, child_end),
                    });
                } else {
                    return Err(self.err_here("invalid JSX attribute value"));
                }
            } else {
                attrs.push(UiJsxAttr::Named {
                    name: attr_name,
                    name_span,
                    value: UiJsxAttrValue::BoolShorthand,
                    span: name_span,
                });
            }
        }

        if self.consume_punct(Punctuator::Divide)? {
            if !self.is_punct(Punctuator::Greater) {
                return Err(self.err_here("expected '>' after '/' in JSX tag"));
            }
            let end_pos = self.token.span.end;
            return Ok((
                UiJsxNode {
                    tag: Some(tag_name),
                    type_args,
                    attrs,
                    children: Vec::new(),
                    self_closing: true,
                    span: Span::new(open_start, end_pos),
                },
                end_pos,
            ));
        }

        if !self.is_punct(Punctuator::Greater) {
            return Err(self.err_here("expected '>' to close JSX opening tag"));
        }
        let gt_end = self.token.span.end;
        let (children, end_pos) = self.parse_jsx_children(Some(&tag_name), gt_end)?;
        Ok((
            UiJsxNode {
                tag: Some(tag_name),
                type_args,
                attrs,
                children,
                self_closing: false,
                span: Span::new(open_start, end_pos),
            },
            end_pos,
        ))
    }

    fn parse_jsx_children(
        &mut self,
        expected_tag: Option<&str>,
        mut cursor: Position,
    ) -> Result<(Vec<UiJsxChild>, Position), UiDiagnostic> {
        let mut children = Vec::new();
        loop {
            let (raw_text, after_text, _) = scan_raw_jsx_text(self.source, cursor);
            if !raw_text.is_empty()
                && let Some(normalized) = normalize_jsx_text(raw_text)
            {
                children.push(UiJsxChild::Text(normalized, Span::new(cursor, after_text)));
            }
            cursor = after_text;
            self.seek_div(cursor)?;

            if self.is_punct(Punctuator::Less) {
                let next_is_slash = self
                    .source
                    .as_bytes()
                    .get(self.token.span.end.byte_offset..)
                    .is_some_and(|rest| {
                        rest.iter()
                            .copied()
                            .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                            == Some(b'/')
                    });
                if next_is_slash {
                    self.advance()?; // `<`
                    self.expect_punct(Punctuator::Divide)?; // `/`
                    if expected_tag.is_some() {
                        let _ = self.parse_jsx_elem_name()?;
                    }
                    if !self.is_punct(Punctuator::Greater) {
                        return Err(self.err_here("expected '>' in JSX closing tag"));
                    }
                    return Ok((children, self.token.span.end));
                }
                let (child, child_end) = self.parse_jsx_node()?;
                children.push(UiJsxChild::Element(Box::new(child)));
                cursor = child_end;
                continue;
            }

            if self.is_punct(Punctuator::LeftBrace) {
                let b_start = self.token.span.start;
                self.advance()?;
                if self.is_punct(Punctuator::RightBrace) {
                    cursor = self.token.span.end;
                    continue;
                }
                let is_spread = self.consume_punct(Punctuator::Ellipsis)?;
                let expr = if is_spread {
                    self.parse_assign_allow_in()?
                } else {
                    self.parse_expr_allow_in()?
                };
                if !self.is_punct(Punctuator::RightBrace) {
                    return Err(self.err_here("expected '}' in JSX child expression"));
                }
                let b_end = self.token.span.end;
                children.push(UiJsxChild::Expr {
                    is_spread,
                    expr,
                    span: Span::new(b_start, b_end),
                });
                cursor = b_end;
                continue;
            }

            return Err(self.err_here("unexpected token in JSX children"));
        }
    }

    fn parse_jsx_ident_part(&mut self) -> Result<(String, Span), UiDiagnostic> {
        let start_span = self.token.span;
        let (mut name, _) = self.expect_ident_or_kw_name()?;
        let mut end_pos = start_span.end;
        while self.is_punct(Punctuator::Minus)
            && self.token.span.start.byte_offset == end_pos.byte_offset
        {
            let minus_end = self.token.span.end;
            self.advance()?;
            name.push('-');
            end_pos = minus_end;
            if self.token.span.start.byte_offset == minus_end.byte_offset {
                match &self.token.kind {
                    TokenKind::Identifier(id) => {
                        name.push_str(&self.ident_text(id));
                        end_pos = self.token.span.end;
                        self.advance()?;
                    }
                    TokenKind::Keyword(kw) => {
                        name.push_str(kw.as_str());
                        end_pos = self.token.span.end;
                        self.advance()?;
                    }
                    TokenKind::Number(num) => {
                        name.push_str(num.raw);
                        end_pos = self.token.span.end;
                        self.advance()?;
                    }
                    _ => break,
                }
            }
        }
        Ok((name, Span::new(start_span.start, end_pos)))
    }

    fn parse_jsx_elem_name(&mut self) -> Result<(String, Span), UiDiagnostic> {
        let (mut name, first_sp) = self.parse_jsx_ident_part()?;
        let mut end = first_sp.end;
        if self.consume_punct(Punctuator::Colon)? {
            let (loc, lsp) = self.parse_jsx_ident_part()?;
            name.push(':');
            name.push_str(&loc);
            end = lsp.end;
            return Ok((name, Span::new(first_sp.start, end)));
        }
        while self.consume_punct(Punctuator::Dot)? {
            let (part, psp) = self.parse_jsx_ident_part()?;
            name.push('.');
            name.push_str(&part);
            end = psp.end;
        }
        Ok((name, Span::new(first_sp.start, end)))
    }

    fn parse_jsx_attr_name(&mut self) -> Result<(String, Span), UiDiagnostic> {
        let (mut name, first_sp) = self.parse_jsx_ident_part()?;
        let mut end = first_sp.end;
        if self.consume_punct(Punctuator::Colon)? {
            let (loc, lsp) = self.parse_jsx_ident_part()?;
            name.push(':');
            name.push_str(&loc);
            end = lsp.end;
        }
        Ok((name, Span::new(first_sp.start, end)))
    }
}
