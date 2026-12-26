use crate::engine::api::error::Error;
use crate::engine::api::error::ErrorKind;
use crate::engine::compiler::hir::CmpOp;
use crate::engine::compiler::hir::HirConstant;
use crate::engine::compiler::hir::HirOp;
use crate::engine::compiler::hir::HirRegionKind;
use crate::engine::compiler::hir::HirTerminator;
use crate::engine::compiler::hir::IdentAccess;
use crate::engine::compiler::hir::IterVar;
use crate::engine::compiler::hir::PrivateAccess;
use crate::engine::compiler::hir::SuperPutOp;
use crate::engine::compiler::hir::UnaryOp;
use crate::engine::compiler::hir::VReg;
use crate::engine::compiler::hir::VRegRange;
use crate::engine::compiler::lexer::Identifier;
use crate::engine::compiler::lexer::Keyword;
use crate::engine::compiler::lexer::LexicalGoal;
use crate::engine::compiler::lexer::NumberKind;
use crate::engine::compiler::lexer::Punctuator;
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::lexer::TemplatePartKind;
use crate::engine::compiler::lexer::Token;
use crate::engine::compiler::lexer::TokenKind;
use crate::engine::compiler::names::NameId;
use crate::engine::compiler::parser::context::ForAssignmentDeclaration;
use crate::engine::compiler::parser::context::ForAssignmentTargetInfo;
use crate::engine::compiler::parser::context::ForHeadDelimiter;
use crate::engine::compiler::parser::context::ForIterationKind;
use crate::engine::compiler::parser::context::IdentifierReference;
use crate::engine::compiler::parser::context::MemberReference;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::IdentifierContext;
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::compiler::parser::literals::parse_number;
use crate::engine::compiler::parser::tokens::for_head_regexp_allowed_after;
use crate::engine::value::JsString;
use crate::engine::value::PrimitiveValue as Value;
use crate::source::SourceOffset;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingSite {
    Declaration,
    Iteration(ForIterationKind),
    Catch,
    Parameter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingPatternKind {
    Array,
    Object,
}

enum ObjectBindingPropertyKey<'source> {
    Fixed {
        key: JsString,
        token: Token<'source>,
        shorthand: Option<Identifier<'source>>,
    },
    Computed {
        key: VReg,
        span: Span,
    },
}

#[derive(Clone, Copy)]
pub(super) struct BindingPatternScan<'source> {
    following: Token<'source>,
    has_object_rest: bool,
    has_assignment: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ParenthesizedParameterScan {
    pub(super) has_assignment: bool,
    pub(super) bound_name_count: Option<usize>,
}

struct FormalParameterBoundNameCounter<I: Iterator> {
    tokens: std::iter::Peekable<I>,
}

impl<'source, I: Iterator<Item = Result<Token<'source>, ()>>> FormalParameterBoundNameCounter<I> {
    fn new(tokens: I) -> Self {
        Self {
            tokens: tokens.peekable(),
        }
    }

    fn count(mut self) -> Option<usize> {
        let mut count = 0usize;
        while self.tokens.peek().is_some() {
            let is_rest = self.consume_punctuator(Punctuator::Ellipsis);
            count = count.checked_add(self.count_binding_target()?)?;
            if self.consume_punctuator(Punctuator::Equal) {
                if is_rest {
                    return None;
                }
                self.skip_expression_until(Punctuator::RightParen)?;
            }
            if self.tokens.peek().is_none() {
                break;
            }
            if !self.consume_punctuator(Punctuator::Comma) {
                return None;
            }
            if is_rest || self.tokens.peek().is_none() {
                break;
            }
        }
        (self.tokens.peek().is_none()).then_some(count)
    }

    fn count_binding_target(&mut self) -> Option<usize> {
        match self.current_kind()? {
            TokenKind::Identifier(_) => {
                self.tokens.next();
                Some(1)
            }
            TokenKind::Punctuator(Punctuator::LeftBracket) => self.count_array_pattern(),
            TokenKind::Punctuator(Punctuator::LeftBrace) => self.count_object_pattern(),
            _ => None,
        }
    }

    fn count_array_pattern(&mut self) -> Option<usize> {
        self.expect_punctuator(Punctuator::LeftBracket)?;
        let mut count = 0usize;
        while !self.consume_punctuator(Punctuator::RightBracket) {
            if self.consume_punctuator(Punctuator::Comma) {
                continue;
            }
            let is_rest = self.consume_punctuator(Punctuator::Ellipsis);
            count = count.checked_add(self.count_binding_target()?)?;
            if self.consume_punctuator(Punctuator::Equal) {
                if is_rest {
                    return None;
                }
                self.skip_expression_until(Punctuator::RightBracket)?;
            }
            if self.consume_punctuator(Punctuator::RightBracket) {
                break;
            }
            if !self.consume_punctuator(Punctuator::Comma) || is_rest {
                return None;
            }
        }
        Some(count)
    }

    fn count_object_pattern(&mut self) -> Option<usize> {
        self.expect_punctuator(Punctuator::LeftBrace)?;
        let mut count = 0usize;
        while !self.consume_punctuator(Punctuator::RightBrace) {
            if self.consume_punctuator(Punctuator::Ellipsis) {
                count = count.checked_add(self.count_binding_target()?)?;
                if !self.consume_punctuator(Punctuator::RightBrace) {
                    return None;
                }
                break;
            }

            let shorthand = match self.current_kind()? {
                TokenKind::Identifier(_) => {
                    self.tokens.next();
                    true
                }
                TokenKind::Keyword(_) | TokenKind::String(_) | TokenKind::Number(_) => {
                    self.tokens.next();
                    false
                }
                TokenKind::Punctuator(Punctuator::LeftBracket) => {
                    self.skip_balanced(Punctuator::LeftBracket)?;
                    false
                }
                _ => return None,
            };

            if self.consume_punctuator(Punctuator::Colon) {
                count = count.checked_add(self.count_binding_target()?)?;
            } else if shorthand {
                count = count.checked_add(1)?;
            } else {
                return None;
            }

            if self.consume_punctuator(Punctuator::Equal) {
                self.skip_expression_until(Punctuator::RightBrace)?;
            }
            if self.consume_punctuator(Punctuator::RightBrace) {
                break;
            }
            if !self.consume_punctuator(Punctuator::Comma) {
                return None;
            }
        }
        Some(count)
    }

    fn skip_expression_until(&mut self, closing: Punctuator) -> Option<()> {
        let mut delimiters = Vec::new();
        while let Some(kind) = self.current_kind() {
            if delimiters.is_empty() && matches!(kind, TokenKind::Punctuator(Punctuator::Comma)) {
                return Some(());
            }
            if delimiters.is_empty()
                && matches!(kind, TokenKind::Punctuator(punctuator) if *punctuator == closing)
            {
                return Some(());
            }
            Self::update_delimiters(kind, &mut delimiters)?;
            self.tokens.next();
        }
        (closing == Punctuator::RightParen && delimiters.is_empty()).then_some(())
    }

    fn skip_balanced(&mut self, opening: Punctuator) -> Option<()> {
        if !matches!(
            self.current_kind(),
            Some(TokenKind::Punctuator(current)) if *current == opening
        ) {
            return None;
        }
        let mut delimiters = Vec::new();
        while let Some(kind) = self.current_kind() {
            Self::update_delimiters(kind, &mut delimiters)?;
            self.tokens.next();
            if delimiters.is_empty() {
                return Some(());
            }
        }
        None
    }

    fn update_delimiters(
        kind: &TokenKind<'source>,
        delimiters: &mut Vec<ForHeadDelimiter>,
    ) -> Option<()> {
        match kind {
            TokenKind::Punctuator(Punctuator::LeftParen) => {
                delimiters.push(ForHeadDelimiter::Parenthesis)
            }
            TokenKind::Punctuator(Punctuator::LeftBracket) => {
                delimiters.push(ForHeadDelimiter::Bracket)
            }
            TokenKind::Punctuator(Punctuator::LeftBrace) => {
                delimiters.push(ForHeadDelimiter::Brace)
            }
            TokenKind::Punctuator(Punctuator::RightParen) => {
                (delimiters.pop() == Some(ForHeadDelimiter::Parenthesis)).then_some(())?;
            }
            TokenKind::Punctuator(Punctuator::RightBracket) => {
                (delimiters.pop() == Some(ForHeadDelimiter::Bracket)).then_some(())?;
            }
            TokenKind::Punctuator(Punctuator::RightBrace) => {
                if delimiters.last() != Some(&ForHeadDelimiter::Template) {
                    (delimiters.pop() == Some(ForHeadDelimiter::Brace)).then_some(())?;
                }
            }
            TokenKind::Template(part) => match part.kind {
                TemplatePartKind::Head => delimiters.push(ForHeadDelimiter::Template),
                TemplatePartKind::Middle => {
                    (delimiters.last() == Some(&ForHeadDelimiter::Template)).then_some(())?;
                }
                TemplatePartKind::Tail => {
                    (delimiters.pop() == Some(ForHeadDelimiter::Template)).then_some(())?;
                }
                TemplatePartKind::NoSubstitution => {}
            },
            _ => {}
        }
        Some(())
    }

    fn current_kind(&mut self) -> Option<&TokenKind<'source>> {
        self.tokens.peek()?.as_ref().ok().map(|token| &token.kind)
    }

    fn consume_punctuator(&mut self, punctuator: Punctuator) -> bool {
        if matches!(self.current_kind(), Some(TokenKind::Punctuator(current)) if *current == punctuator)
        {
            self.tokens.next();
            true
        } else {
            false
        }
    }

    fn expect_punctuator(&mut self, punctuator: Punctuator) -> Option<()> {
        self.consume_punctuator(punctuator).then_some(())
    }
}

/// Prepared DestructuringAssignmentTarget. All evaluated sub-expressions are
/// held directly in single-assignment [`VReg`]s.
enum DestructuringAssignmentReference {
    Identifier(IdentifierReference),
    Member(MemberReference),
}

impl DestructuringAssignmentReference {
    fn inferred_name(&self) -> Option<NameId> {
        match self {
            Self::Identifier(reference) => Some(reference.name),
            Self::Member(_) => None,
        }
    }

    fn site(&self) -> Result<SourceOffset, Error> {
        match self {
            Self::Identifier(reference) => source_offset(reference.span),
            Self::Member(
                MemberReference::Field { site, .. }
                | MemberReference::Computed { site, .. }
                | MemberReference::Super { site, .. }
                | MemberReference::Private { site, .. },
            ) => Ok(*site),
        }
    }
}

impl<'source> Parser<'source> {
    /// Lower a direct AssignmentPattern while preserving the complete
    /// right-hand-side value as the AssignmentExpression result. Parsing is
    /// control-inverted: the pattern block is emitted first, then the RHS
    /// block is parsed in source order and passes its `VReg` into the pattern.
    pub(super) fn parse_array_assignment_expression(&mut self) -> Result<(), Error> {
        self.parse_assignment_pattern_expression(BindingPatternKind::Array)
    }

    pub(super) fn parse_object_assignment_expression(&mut self) -> Result<(), Error> {
        self.parse_assignment_pattern_expression(BindingPatternKind::Object)
    }

    fn parse_assignment_pattern_expression(
        &mut self,
        pattern: BindingPatternKind,
    ) -> Result<(), Error> {
        let init_bb = self.alloc_block();
        let assign_bb = self.alloc_block();
        let rhs_param = self.current_ir_mut().hir.add_block_param(assign_bb);
        let done_bb = self.alloc_block();

        self.seal_with_goto(init_bb, &[]);

        self.switch_to_block(assign_bb);
        self.parse_assignment_pattern(pattern, rhs_param)?;
        self.seal_with_goto(done_bb, &[]);

        self.switch_to_block(init_bb);
        self.expect_punctuator(Punctuator::Equal)?;
        // QuickJS restores PF_IN_ACCEPTED for a destructuring RHS even when
        // the enclosing expression is an ExpressionNoIn.
        self.parse_assignment_allow_in()?;
        let rhs = self.pop_val()?;
        self.anonymous_function_definition = None;
        self.seal_with_goto(assign_bb, &[rhs]);

        self.switch_to_block(done_bb);
        self.push_val(rhs_param);
        self.clear_tail_refs();
        Ok(())
    }

    /// Consume the value delivered by a synchronous for-in/of edge.
    pub(super) fn parse_for_array_assignment_pattern(
        &mut self,
        _iteration_kind: ForIterationKind,
    ) -> Result<ForAssignmentTargetInfo, Error> {
        let val = self.pop_val()?;
        self.parse_for_assignment_pattern(BindingPatternKind::Array, val)
    }

    pub(super) fn parse_for_object_assignment_pattern(
        &mut self,
        _iteration_kind: ForIterationKind,
    ) -> Result<ForAssignmentTargetInfo, Error> {
        let val = self.pop_val()?;
        self.parse_for_assignment_pattern(BindingPatternKind::Object, val)
    }

    fn parse_for_assignment_pattern(
        &mut self,
        pattern: BindingPatternKind,
        val: VReg,
    ) -> Result<ForAssignmentTargetInfo, Error> {
        self.parse_assignment_pattern(pattern, val)?;
        Ok(ForAssignmentTargetInfo {
            declaration: ForAssignmentDeclaration::Assignment,
            var_initializer: None,
            is_destructuring: true,
        })
    }

    /// Parse a BindingPattern whose initializer appears after the pattern in
    /// source order.
    pub(super) fn parse_array_binding_declaration(
        &mut self,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
    ) -> Result<(), Error> {
        self.parse_binding_declaration(declaration, is_const, BindingPatternKind::Array)
    }

    pub(super) fn parse_object_binding_declaration(
        &mut self,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
    ) -> Result<(), Error> {
        self.parse_binding_declaration(declaration, is_const, BindingPatternKind::Object)
    }

    /// Consume the exception value delivered at a Catch target and initialize
    /// every BoundName as a mutable lexical in the statically selected catch
    /// scope.
    pub(super) fn parse_catch_array_binding_pattern(&mut self) -> Result<(), Error> {
        self.parse_catch_binding_pattern(BindingPatternKind::Array)
    }

    pub(super) fn parse_catch_object_binding_pattern(&mut self) -> Result<(), Error> {
        self.parse_catch_binding_pattern(BindingPatternKind::Object)
    }

    fn parse_catch_binding_pattern(&mut self, pattern: BindingPatternKind) -> Result<(), Error> {
        let exc = self.pop_val()?;
        self.parse_nested_binding_element(
            ForAssignmentDeclaration::Lexical,
            false,
            BindingSite::Catch,
            false,
            pattern,
            exc,
        )
    }

    fn parse_binding_declaration(
        &mut self,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        pattern: BindingPatternKind,
    ) -> Result<(), Error> {
        if !matches!(
            declaration,
            ForAssignmentDeclaration::Var | ForAssignmentDeclaration::Lexical
        ) {
            return Err(Error::internal(
                "binding pattern received a non-declaration target",
            ));
        }

        let pattern_span = self.current().span;
        if !self.binding_initializer_ahead(pattern) {
            return Err(Error::syntax("variable name expected", pattern_span));
        }
        let init_bb = self.alloc_block();
        let assign_bb = self.alloc_block();
        let rhs_param = self.current_ir_mut().hir.add_block_param(assign_bb);
        let done_bb = self.alloc_block();

        self.seal_with_goto(init_bb, &[]);

        self.switch_to_block(assign_bb);
        self.parse_binding_pattern(
            pattern,
            declaration,
            is_const,
            BindingSite::Declaration,
            rhs_param,
        )?;
        self.seal_with_goto(done_bb, &[]);

        self.switch_to_block(init_bb);
        if !self.consume_punctuator(Punctuator::Equal)? {
            if let TokenKind::Punctuator(punctuator) = self.current().kind {
                return Err(self.syntax_here(format!(
                    "unexpected token in expression: '{}'",
                    punctuator.as_str()
                )));
            }
            return Err(Error::syntax("variable name expected", pattern_span));
        }
        // QuickJS's destructuring helper always restores PF_IN_ACCEPTED for
        // the whole-pattern initializer, including inside a classic-for NoIn
        // head. Ordinary identifier declarators continue to use NoIn.
        self.parse_assignment_allow_in()?;
        let rhs = self.pop_val()?;
        // NamedEvaluation applies to a default initializer at an individual
        // binding leaf, not to the iterable which feeds the whole pattern.
        self.anonymous_function_definition = None;
        self.seal_with_goto(assign_bb, &[rhs]);

        self.switch_to_block(done_bb);
        Ok(())
    }

    /// QuickJS first skip-scans a declaration pattern and enters
    /// `js_parse_destructuring_element` only when the matching outer closer is
    /// followed by `=`. This preserves declaration-level error priority for a
    /// malformed or nested pattern which has no top-level initializer.
    fn binding_initializer_ahead(&self, pattern: BindingPatternKind) -> bool {
        match pattern {
            BindingPatternKind::Array => self.array_binding_following_token(),
            BindingPatternKind::Object => self.object_binding_following_token(),
        }
        .is_some_and(|token| matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal)))
    }

    pub(super) fn array_assignment_pattern_ahead(&self) -> bool {
        self.is_punctuator(Punctuator::LeftBracket)
            && self
                .array_binding_following_token()
                .is_some_and(|token| matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal)))
    }

    pub(super) fn object_assignment_pattern_ahead(&self) -> bool {
        self.is_punctuator(Punctuator::LeftBrace)
            && self
                .object_binding_following_token()
                .is_some_and(|token| matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal)))
    }

    pub(super) fn for_array_assignment_pattern_ahead(
        &self,
        iteration_kind: ForIterationKind,
    ) -> bool {
        self.array_binding_following_token()
            .is_some_and(|token| Self::is_iteration_delimiter(&token, iteration_kind))
    }

    pub(super) fn for_object_assignment_pattern_ahead(
        &self,
        iteration_kind: ForIterationKind,
    ) -> bool {
        self.object_binding_following_token()
            .is_some_and(|token| Self::is_iteration_delimiter(&token, iteration_kind))
    }

    fn is_iteration_delimiter(token: &Token<'source>, iteration_kind: ForIterationKind) -> bool {
        match iteration_kind {
            ForIterationKind::In => matches!(token.kind, TokenKind::Keyword(Keyword::In)),
            ForIterationKind::Of => matches!(
                &token.kind,
                TokenKind::Identifier(identifier)
                    if identifier.raw == "of" && !identifier.has_escape
            ),
        }
    }

    /// Return the first token after the matching closer without committing the
    /// lexer. QuickJS uses this skip-scan both to recognize a nested binding
    /// pattern and to prioritize a nested-rest default error before parsing or
    /// registering any inner leaf.
    fn array_binding_following_token(&self) -> Option<Token<'source>> {
        self.binding_pattern_following_token(Punctuator::LeftBracket)
    }

    fn object_binding_following_token(&self) -> Option<Token<'source>> {
        self.binding_pattern_following_token(Punctuator::LeftBrace)
    }

    /// Report whether the matching ObjectBindingPattern contains a rest
    /// property at its own nesting level. QuickJS knows `has_ellipsis` before
    /// lowering the first property and therefore creates the exclusion object
    /// before any computed key or getter can run.
    fn object_binding_has_rest(&self) -> bool {
        self.binding_pattern_scan(Punctuator::LeftBrace)
            .is_some_and(|scan| scan.has_object_rest)
    }

    pub(super) fn parenthesized_parameter_scan(&self) -> Option<ParenthesizedParameterScan> {
        let start = self.current().span.start.byte_offset;
        let context = self.lexer.context();
        if let Some((offset, lex_context, result)) = self.lookahead.borrow().parameter_scan
            && (offset, lex_context) == (start, context)
        {
            return result;
        }
        let result = self.scan_parenthesized_parameters();
        self.lookahead.borrow_mut().parameter_scan = Some((start, context, result));
        result
    }

    fn scan_parenthesized_parameters(&self) -> Option<ParenthesizedParameterScan> {
        let mut assignment_seen = false;
        let scan = self
            .binding_pattern_scan_recording_assignment(Punctuator::LeftParen, &mut assignment_seen);
        let has_assignment = scan
            .as_ref()
            .map(|scan| scan.has_assignment)
            // QuickJS stops its skip scan at the 256-level delimiter bound but
            // still publishes bits accumulated before that point. In particular,
            // an earlier `=` must create the argument scope even when the suffix is
            // too deep for the lookahead scanner to finish.
            .or_else(|| assignment_seen.then_some(true))?;
        let bound_name_count = has_assignment
            .then(|| self.parenthesized_parameter_tokens())
            .flatten()
            .and_then(|tokens| FormalParameterBoundNameCounter::new(tokens).count());
        Some(ParenthesizedParameterScan {
            has_assignment,
            bound_name_count,
        })
    }

    fn parenthesized_parameter_tokens(
        &self,
    ) -> Option<impl Iterator<Item = Result<Token<'source>, ()>> + '_> {
        if !self.is_punctuator(Punctuator::LeftParen) {
            return None;
        }
        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.start);
        if !matches!(
            self.probe_token(&mut lexer, LexicalGoal::Div).ok()?.kind,
            TokenKind::Punctuator(Punctuator::LeftParen)
        ) {
            return None;
        }

        let mut delimiters = self.delimiter_stack();
        delimiters.push(ForHeadDelimiter::Parenthesis);
        let mut goal = LexicalGoal::Div;
        let mut regexp_allowed = true;
        let mut finished = false;
        Some(std::iter::from_fn(move || {
            if finished {
                return None;
            }
            let result = (|| -> Result<Option<Token<'source>>, ()> {
                let requested_goal = goal;
                goal = LexicalGoal::Div;
                let mut token = self
                    .probe_token(&mut lexer, requested_goal)
                    .map_err(|_| ())?;
                if requested_goal == LexicalGoal::Div
                    && regexp_allowed
                    && matches!(
                        token.kind,
                        TokenKind::Punctuator(Punctuator::Divide | Punctuator::DivideAssign)
                    )
                {
                    lexer.seek(token.span.start);
                    token = self
                        .probe_token(&mut lexer, LexicalGoal::RegExp)
                        .map_err(|_| ())?;
                }

                let root_close =
                    matches!(token.kind, TokenKind::Punctuator(Punctuator::RightParen))
                        && delimiters.as_slice() == [ForHeadDelimiter::Parenthesis];
                if root_close {
                    return Ok(None);
                }

                match &token.kind {
                    TokenKind::Punctuator(Punctuator::LeftParen) => {
                        delimiters.push(ForHeadDelimiter::Parenthesis);
                    }
                    TokenKind::Punctuator(Punctuator::LeftBracket) => {
                        delimiters.push(ForHeadDelimiter::Bracket);
                    }
                    TokenKind::Punctuator(Punctuator::LeftBrace) => {
                        delimiters.push(ForHeadDelimiter::Brace);
                    }
                    TokenKind::Punctuator(Punctuator::RightParen) => {
                        if delimiters.pop() != Some(ForHeadDelimiter::Parenthesis) {
                            return Err(());
                        }
                    }
                    TokenKind::Punctuator(Punctuator::RightBracket) => {
                        if delimiters.pop() != Some(ForHeadDelimiter::Bracket) {
                            return Err(());
                        }
                    }
                    TokenKind::Punctuator(Punctuator::RightBrace) => {
                        if delimiters.last() == Some(&ForHeadDelimiter::Template) {
                            goal = LexicalGoal::TemplateContinuation;
                            regexp_allowed = true;
                            return Ok(Some(token));
                        }
                        if delimiters.pop() != Some(ForHeadDelimiter::Brace) {
                            return Err(());
                        }
                    }
                    TokenKind::Template(part) => match part.kind {
                        TemplatePartKind::Head => {
                            delimiters.push(ForHeadDelimiter::Template);
                        }
                        TemplatePartKind::Middle => {
                            if delimiters.last() != Some(&ForHeadDelimiter::Template) {
                                return Err(());
                            }
                        }
                        TemplatePartKind::Tail => {
                            if delimiters.pop() != Some(ForHeadDelimiter::Template) {
                                return Err(());
                            }
                        }
                        TemplatePartKind::NoSubstitution => {}
                    },
                    TokenKind::Eof => return Err(()),
                    _ => {}
                }
                regexp_allowed = for_head_regexp_allowed_after(&token.kind);
                Ok(Some(token))
            })();
            match result {
                Ok(Some(token)) => Some(Ok(token)),
                Ok(None) => {
                    finished = true;
                    None
                }
                Err(()) => {
                    finished = true;
                    Some(Err(()))
                }
            }
        }))
    }

    fn binding_pattern_following_token(&self, opening: Punctuator) -> Option<Token<'source>> {
        self.binding_pattern_scan(opening)
            .map(|scan| scan.following)
    }

    fn binding_pattern_scan(&self, opening: Punctuator) -> Option<BindingPatternScan<'source>> {
        let mut assignment_seen = false;
        self.binding_pattern_scan_recording_assignment(opening, &mut assignment_seen)
    }

    fn binding_pattern_scan_recording_assignment(
        &self,
        opening: Punctuator,
        assignment_seen: &mut bool,
    ) -> Option<BindingPatternScan<'source>> {
        use crate::engine::compiler::parser::lookahead::BindingScanMemo;
        if !self.is_punctuator(opening) {
            return None;
        }
        let start = self.current().span.start.byte_offset;
        let context = self.lexer.context();
        if let Some(memo) = self.lookahead.borrow().binding_scan
            && (memo.start, memo.context, memo.opening) == (start, context, opening)
        {
            *assignment_seen |= memo.assignment_seen;
            return memo.scan;
        }
        let mut seen = false;
        let scan = self.scan_binding_pattern(opening, &mut seen);
        self.lookahead.borrow_mut().binding_scan = Some(BindingScanMemo {
            start,
            context,
            opening,
            scan,
            assignment_seen: seen,
        });
        *assignment_seen |= seen;
        scan
    }

    fn scan_binding_pattern(
        &self,
        opening: Punctuator,
        assignment_seen: &mut bool,
    ) -> Option<BindingPatternScan<'source>> {
        if !self.is_punctuator(opening) {
            return None;
        }
        let root = match opening {
            Punctuator::LeftParen => ForHeadDelimiter::Parenthesis,
            Punctuator::LeftBracket => ForHeadDelimiter::Bracket,
            Punctuator::LeftBrace => ForHeadDelimiter::Brace,
            _ => return None,
        };

        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.start);
        let mut delimiters = self.delimiter_stack();
        let mut goal = LexicalGoal::Div;
        let mut regexp_allowed = true;
        let mut has_object_rest = false;
        let mut has_assignment = false;

        loop {
            let requested_goal = goal;
            goal = LexicalGoal::Div;
            let Ok(mut token) = self.probe_token(&mut lexer, requested_goal) else {
                return None;
            };
            if requested_goal == LexicalGoal::Div
                && regexp_allowed
                && matches!(
                    token.kind,
                    TokenKind::Punctuator(Punctuator::Divide | Punctuator::DivideAssign)
                )
            {
                lexer.seek(token.span.start);
                let Ok(regexp) = self.probe_token(&mut lexer, LexicalGoal::RegExp) else {
                    return None;
                };
                token = regexp;
            }

            if root == ForHeadDelimiter::Brace
                && delimiters.as_slice() == [ForHeadDelimiter::Brace]
                && matches!(token.kind, TokenKind::Punctuator(Punctuator::Ellipsis))
            {
                has_object_rest = true;
            }
            if matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal)) {
                has_assignment = true;
                *assignment_seen = true;
            }

            match &token.kind {
                TokenKind::Punctuator(Punctuator::LeftParen) => {
                    if delimiters.len() >= 255 {
                        return None;
                    }
                    delimiters.push(ForHeadDelimiter::Parenthesis);
                }
                TokenKind::Punctuator(Punctuator::LeftBracket) => {
                    if delimiters.len() >= 255 {
                        return None;
                    }
                    delimiters.push(ForHeadDelimiter::Bracket);
                }
                TokenKind::Punctuator(Punctuator::LeftBrace) => {
                    if delimiters.len() >= 255 {
                        return None;
                    }
                    delimiters.push(ForHeadDelimiter::Brace);
                }
                TokenKind::Punctuator(Punctuator::RightParen) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Parenthesis) {
                        return None;
                    }
                    if root == ForHeadDelimiter::Parenthesis && delimiters.is_empty() {
                        return Some(BindingPatternScan {
                            following: self.probe_token(&mut lexer, LexicalGoal::Div).ok()?,
                            has_object_rest,
                            has_assignment,
                        });
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBracket) => {
                    if delimiters.pop() != Some(ForHeadDelimiter::Bracket) {
                        return None;
                    }
                    if root == ForHeadDelimiter::Bracket && delimiters.is_empty() {
                        return Some(BindingPatternScan {
                            following: self.probe_token(&mut lexer, LexicalGoal::Div).ok()?,
                            has_object_rest,
                            has_assignment,
                        });
                    }
                }
                TokenKind::Punctuator(Punctuator::RightBrace) => {
                    if delimiters.last() == Some(&ForHeadDelimiter::Template) {
                        goal = LexicalGoal::TemplateContinuation;
                        regexp_allowed = true;
                        continue;
                    }
                    if delimiters.pop() != Some(ForHeadDelimiter::Brace) {
                        return None;
                    }
                    if root == ForHeadDelimiter::Brace && delimiters.is_empty() {
                        return Some(BindingPatternScan {
                            following: self.probe_token(&mut lexer, LexicalGoal::Div).ok()?,
                            has_object_rest,
                            has_assignment,
                        });
                    }
                }
                TokenKind::Template(part) => match part.kind {
                    TemplatePartKind::Head => {
                        if delimiters.len() >= 255 {
                            return None;
                        }
                        delimiters.push(ForHeadDelimiter::Template);
                    }
                    TemplatePartKind::Middle => {
                        if delimiters.last() != Some(&ForHeadDelimiter::Template) {
                            return None;
                        }
                    }
                    TemplatePartKind::Tail => {
                        if delimiters.pop() != Some(ForHeadDelimiter::Template) {
                            return None;
                        }
                    }
                    TemplatePartKind::NoSubstitution => {}
                },
                TokenKind::Eof => return None,
                _ => {}
            }
            regexp_allowed = for_head_regexp_allowed_after(&token.kind);
        }
    }

    /// Lower the declaration slice of QuickJS
    /// `js_parse_destructuring_element` for a for-in/of head. The value yielded
    /// by the outer enumeration becomes a second, nested iterator record.
    pub(super) fn parse_for_array_binding_pattern(
        &mut self,
        iteration_kind: ForIterationKind,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
    ) -> Result<ForAssignmentTargetInfo, Error> {
        self.parse_for_binding_pattern(
            iteration_kind,
            declaration,
            is_const,
            BindingPatternKind::Array,
        )
    }

    pub(super) fn parse_for_object_binding_pattern(
        &mut self,
        iteration_kind: ForIterationKind,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
    ) -> Result<ForAssignmentTargetInfo, Error> {
        self.parse_for_binding_pattern(
            iteration_kind,
            declaration,
            is_const,
            BindingPatternKind::Object,
        )
    }

    fn parse_for_binding_pattern(
        &mut self,
        iteration_kind: ForIterationKind,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        pattern: BindingPatternKind,
    ) -> Result<ForAssignmentTargetInfo, Error> {
        if !matches!(
            declaration,
            ForAssignmentDeclaration::Var | ForAssignmentDeclaration::Lexical
        ) {
            return Err(Error::internal(
                "binding pattern received a non-declaration target",
            ));
        }
        let val = self.pop_val()?;
        self.parse_binding_pattern(
            pattern,
            declaration,
            is_const,
            BindingSite::Iteration(iteration_kind),
            val,
        )?;
        Ok(ForAssignmentTargetInfo {
            declaration,
            var_initializer: None,
            is_destructuring: true,
        })
    }

    pub(super) fn parse_array_parameter_binding_pattern(
        &mut self,
        argument: u16,
    ) -> Result<bool, Error> {
        self.parse_parameter_binding_pattern(argument, BindingPatternKind::Array)
    }

    pub(super) fn parse_object_parameter_binding_pattern(
        &mut self,
        argument: u16,
    ) -> Result<bool, Error> {
        self.parse_parameter_binding_pattern(argument, BindingPatternKind::Object)
    }

    pub(super) fn parse_array_rest_parameter_binding_pattern(
        &mut self,
        start: u16,
    ) -> Result<bool, Error> {
        self.parse_rest_parameter_binding_pattern(start, BindingPatternKind::Array)
    }

    pub(super) fn parse_object_rest_parameter_binding_pattern(
        &mut self,
        start: u16,
    ) -> Result<bool, Error> {
        self.parse_rest_parameter_binding_pattern(start, BindingPatternKind::Object)
    }

    fn parse_rest_parameter_binding_pattern(
        &mut self,
        start: u16,
        pattern: BindingPatternKind,
    ) -> Result<bool, Error> {
        let (_, val) = self.emit_val_op_at(HirOp::Rest(start), None);
        self.parse_parameter_binding_pattern_value(val, pattern)
    }

    fn parse_parameter_binding_pattern(
        &mut self,
        argument: u16,
        pattern: BindingPatternKind,
    ) -> Result<bool, Error> {
        let (_, val) = self.emit_val_op_at(HirOp::GetArg(argument), None);
        self.parse_parameter_binding_pattern_value(val, pattern)
    }

    fn parse_parameter_binding_pattern_value(
        &mut self,
        val: VReg,
        pattern: BindingPatternKind,
    ) -> Result<bool, Error> {
        let opening = match pattern {
            BindingPatternKind::Array => Punctuator::LeftBracket,
            BindingPatternKind::Object => Punctuator::LeftBrace,
        };
        let has_initializer = self
            .binding_pattern_following_token(opening)
            .is_some_and(|token| matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal)));
        if !has_initializer {
            self.parse_binding_pattern(
                pattern,
                ForAssignmentDeclaration::Var,
                false,
                BindingSite::Parameter,
                val,
            )?;
            return Ok(false);
        }

        let assign_bb = self.alloc_block();
        let elem_val = self.current_ir_mut().hir.add_block_param(assign_bb);
        let init_bb = self.alloc_block();
        let done_bb = self.alloc_block();

        let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
        let (_, is_undef) = self.emit_val_op_at(
            HirOp::Compare {
                op: CmpOp::StrictEq,
                lhs: val,
                rhs: undef,
            },
            None,
        );
        let else_args = self.current_ir_mut().hir.push_args(&[val]);
        self.terminate(
            HirTerminator::Branch {
                cond: is_undef,
                then_block: init_bb,
                then_args: VRegRange::EMPTY,
                else_block: assign_bb,
                else_args,
            },
            None,
        );

        self.switch_to_block(assign_bb);
        self.parse_binding_pattern(
            pattern,
            ForAssignmentDeclaration::Var,
            false,
            BindingSite::Parameter,
            elem_val,
        )?;
        self.expect_punctuator(Punctuator::Equal)?;
        self.seal_with_goto(done_bb, &[]);

        self.switch_to_block(init_bb);
        self.parse_assignment_allow_in()?;
        let def_val = self.pop_val()?;
        self.anonymous_function_definition = None;
        self.seal_with_goto(assign_bb, &[def_val]);

        self.switch_to_block(done_bb);
        Ok(true)
    }

    fn emit_default_value(
        &mut self,
        val: VReg,
        inferred_name: Option<NameId>,
    ) -> Result<VReg, Error> {
        if !self.consume_punctuator(Punctuator::Equal)? {
            return Ok(val);
        }
        let def_bb = self.alloc_block();
        let join_bb = self.alloc_block();
        let join_val = self.current_ir_mut().hir.add_block_param(join_bb);

        let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
        let (_, is_undef) = self.emit_val_op_at(
            HirOp::Compare {
                op: CmpOp::StrictEq,
                lhs: val,
                rhs: undef,
            },
            None,
        );
        let else_args = self.current_ir_mut().hir.push_args(&[val]);
        self.terminate(
            HirTerminator::Branch {
                cond: is_undef,
                then_block: def_bb,
                then_args: VRegRange::EMPTY,
                else_block: join_bb,
                else_args,
            },
            None,
        );

        self.switch_to_block(def_bb);
        // QuickJS parses an individual destructuring default with
        // PF_IN_ACCEPTED even when the enclosing classic-for initializer uses
        // the NoIn grammar.
        self.parse_assignment_allow_in()?;
        let def_val = self.pop_val()?;
        let anonymous_default = self.take_anonymous_function_definition();
        if let (Some(definition), Some(name)) = (anonymous_default, inferred_name) {
            let js_name = JsString::try_from_utf8(self.names.name(name))?;
            let name_constant =
                self.add_constant(HirConstant::Primitive(Value::String(js_name)))?;
            self.emit_anonymous_set_name_fixed(definition, def_val, name_constant)?;
        }
        self.seal_with_goto(join_bb, &[def_val]);

        self.switch_to_block(join_bb);
        Ok(join_val)
    }

    fn parse_assignment_pattern(
        &mut self,
        pattern: BindingPatternKind,
        val: VReg,
    ) -> Result<(), Error> {
        match pattern {
            BindingPatternKind::Array => self.parse_array_assignment_pattern(val),
            BindingPatternKind::Object => self.parse_object_assignment_pattern(val),
        }
    }

    /// Consume one already-evaluated value with an ArrayAssignmentPattern.
    /// Each leaf prepares its complete lvalue before IteratorStep.
    fn parse_array_assignment_pattern(&mut self, iterable: VReg) -> Result<(), Error> {
        self.expect_punctuator(Punctuator::LeftBracket)?;
        let outer_region = self.current_region();
        let iter = self.acquire_iter_var()?;
        let iter_region = self.current_ir_mut().hir.push_region(
            outer_region,
            HirRegionKind::Iterator { iter },
            None,
        );
        self.emit_void_at(
            HirOp::IterStart {
                iter,
                iterable,
                generic: false,
            },
            None,
        );
        let iter_bb = self.alloc_block_in(iter_region);
        self.seal_with_goto(iter_bb, &[]);
        self.switch_to_block(iter_bb);
        self.push_destructuring_iterator_control(outer_region, iter);

        while !self.is_punctuator(Punctuator::RightBracket) {
            let is_rest = self.consume_punctuator(Punctuator::Ellipsis)?;
            let element_span = self.current().span;
            if is_rest
                && matches!(
                    self.current().kind,
                    TokenKind::Punctuator(Punctuator::Comma | Punctuator::RightBracket)
                )
            {
                return Err(Error::syntax("missing binding pattern...", element_span));
            }

            let nested_object_follow = self
                .is_punctuator(Punctuator::LeftBrace)
                .then(|| self.object_binding_following_token())
                .flatten();
            let nested_array_follow = self
                .is_punctuator(Punctuator::LeftBracket)
                .then(|| self.array_binding_following_token())
                .flatten();
            let nested_pattern = self.nested_binding_pattern_kind(Punctuator::RightBracket);
            if let Some(pattern) = nested_pattern {
                let nested_follow = match pattern {
                    BindingPatternKind::Array => nested_array_follow.as_ref(),
                    BindingPatternKind::Object => nested_object_follow.as_ref(),
                };
                if is_rest
                    && nested_follow.is_some_and(|token| {
                        matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal))
                    })
                {
                    return Err(Error::syntax(
                        "rest element cannot have a default value",
                        element_span,
                    ));
                }
                let elem = if is_rest {
                    self.emit_array_rest(iter, None)?
                } else {
                    let done_dst = self.current_ir_mut().hir.fresh_vreg();
                    self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, None)
                        .1
                };
                self.parse_nested_assignment_element(pattern, is_rest, elem)?;
            } else if !is_rest && self.consume_punctuator(Punctuator::Comma)? {
                let done_dst = self.current_ir_mut().hir.fresh_vreg();
                let _ = self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, None);
                continue;
            } else {
                self.parse_array_assignment_leaf(iter, is_rest)?;
            }

            if self.is_punctuator(Punctuator::RightBracket) {
                break;
            }
            if is_rest {
                return Err(self.syntax_here("rest element must be the last one"));
            }
            self.expect_punctuator(Punctuator::Comma)?;
        }

        self.expect_punctuator(Punctuator::RightBracket)?;
        let close_bb = self.alloc_block_in(outer_region);
        self.seal_with_goto(close_bb, &[]);
        self.switch_to_block(close_bb);
        self.emit_void_at(HirOp::IterClose(iter), None);
        self.pop_destructuring_iterator_control()?;
        self.release_iter_var(iter);
        self.anonymous_function_definition = None;
        Ok(())
    }

    fn parse_array_assignment_leaf(&mut self, iter: IterVar, is_rest: bool) -> Result<(), Error> {
        let target = self.parse_destructuring_assignment_reference()?;
        let inferred_name = target.inferred_name();
        let target_site = target.site()?;

        let val = if is_rest {
            self.emit_array_rest(iter, Some(target_site))?
        } else {
            let done_dst = self.current_ir_mut().hir.fresh_vreg();
            let (_, elem) =
                self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, Some(target_site));
            self.emit_default_value(elem, inferred_name)?
        };

        self.emit_destructuring_assignment_put(target, val)
    }

    /// Parse a syntactic LeftHandSideExpression and leave only its Reference
    /// operands as `VReg`s.
    fn parse_destructuring_assignment_reference(
        &mut self,
    ) -> Result<DestructuringAssignmentReference, Error> {
        self.parse_left_hand_side_expression()?;
        if self.current_ir().context.last_optional_chain.is_some() {
            return Err(self.syntax_here("invalid destructuring target"));
        }
        if let Some(target) = self.take_tail_identifier_reference()? {
            self.validate_identifier_assignment_target(&target)?;
            return Ok(DestructuringAssignmentReference::Identifier(target));
        }
        if let Some(target) = self.take_tail_member_reference()? {
            return Ok(DestructuringAssignmentReference::Member(target));
        }
        Err(self.syntax_here("invalid destructuring target"))
    }

    /// Consume both the prepared Reference and the assigned value.
    fn emit_destructuring_assignment_put(
        &mut self,
        target: DestructuringAssignmentReference,
        val: VReg,
    ) -> Result<(), Error> {
        match target {
            DestructuringAssignmentReference::Identifier(target) => {
                self.emit_ident_write(
                    target.name,
                    target.span,
                    target.scope,
                    IdentAccess::Put,
                    val,
                    None,
                )?;
            }
            DestructuringAssignmentReference::Member(MemberReference::Field { obj, key, site }) => {
                self.emit_void_at(
                    HirOp::PutField {
                        obj,
                        name: key,
                        val,
                    },
                    Some(site),
                );
            }
            DestructuringAssignmentReference::Member(MemberReference::Computed {
                obj,
                key,
                site,
            }) => {
                self.emit_void_at(HirOp::PutElem { obj, key, val }, Some(site));
            }
            DestructuringAssignmentReference::Member(MemberReference::Super {
                recv,
                base,
                key,
                site,
            }) => {
                if self.is_summary() {
                    self.emit_void_at(HirOp::PutSuperValue(0), Some(site));
                } else {
                    let idx = u32::try_from(self.current_ir().hir.cold.super_puts.len()).map_err(
                        |_| Error::new(ErrorKind::JsInternal, "too many compiler operands"),
                    )?;
                    self.current_ir_mut().hir.cold.super_puts.push(SuperPutOp {
                        recv,
                        base,
                        key,
                        val,
                    });
                    self.emit_void_at(HirOp::PutSuperValue(idx), Some(site));
                }
            }
            DestructuringAssignmentReference::Member(MemberReference::Private {
                obj,
                name,
                span,
                scope,
                site,
            }) => {
                self.emit_unresolved_private(
                    name,
                    span,
                    scope,
                    PrivateAccess::Put,
                    obj,
                    val,
                    Some(site),
                )?;
            }
        }
        self.anonymous_function_definition = None;
        Ok(())
    }

    /// A default following a nested pattern is parsed after that complete
    /// pattern in source order but must execute before its inner IterStart.
    fn parse_nested_assignment_element(
        &mut self,
        pattern: BindingPatternKind,
        is_rest: bool,
        val: VReg,
    ) -> Result<(), Error> {
        if is_rest {
            self.parse_assignment_pattern(pattern, val)?;
            if self.is_punctuator(Punctuator::Equal) {
                return Err(self.syntax_here("rest element cannot have a default value"));
            }
            return Ok(());
        }

        let entry_bb = self.current_block();
        let assign_bb = self.alloc_block();
        let elem_val = self.current_ir_mut().hir.add_block_param(assign_bb);
        let init_bb = self.alloc_block();
        let done_bb = self.alloc_block();

        let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
        let (_, is_undef) = self.emit_val_op_at(
            HirOp::Compare {
                op: CmpOp::StrictEq,
                lhs: val,
                rhs: undef,
            },
            None,
        );
        let else_args = self.current_ir_mut().hir.push_args(&[val]);
        self.terminate(
            HirTerminator::Branch {
                cond: is_undef,
                then_block: init_bb,
                then_args: VRegRange::EMPTY,
                else_block: assign_bb,
                else_args,
            },
            None,
        );

        self.switch_to_block(assign_bb);
        self.parse_assignment_pattern(pattern, elem_val)?;
        self.seal_with_goto(done_bb, &[]);

        if self.consume_punctuator(Punctuator::Equal)? {
            self.switch_to_block(init_bb);
            self.parse_assignment_allow_in()?;
            let def_val = self.pop_val()?;
            self.anonymous_function_definition = None;
            self.seal_with_goto(assign_bb, &[def_val]);
        } else if !self.is_summary() {
            // No default: rewrite entry_bb directly to Goto(assign_bb, [val]).
            let args = self.current_ir_mut().hir.push_args(&[val]);
            self.current_ir_mut().hir.blocks[entry_bb.index()].term = HirTerminator::Goto {
                target: assign_bb,
                args,
            };
        }

        self.switch_to_block(done_bb);
        Ok(())
    }

    /// Consume one already-evaluated value with an ObjectAssignmentPattern.
    fn parse_object_assignment_pattern(&mut self, val: VReg) -> Result<(), Error> {
        let pattern_span = self.current().span;
        let has_rest = self.object_binding_has_rest();
        self.expect_punctuator(Punctuator::LeftBrace)?;
        let (_, source) = self.emit_val_op_at(
            HirOp::Unary {
                op: UnaryOp::ToObject,
                src: val,
            },
            Some(source_offset(pattern_span)?),
        );
        let excluded = if has_rest {
            Some(self.emit_val_op_at(HirOp::NewObject(0), None).1)
        } else {
            None
        };

        while !self.is_punctuator(Punctuator::RightBrace) {
            if self.is_punctuator(Punctuator::Ellipsis) {
                self.parse_object_assignment_rest(source, excluded)?;
                break;
            }

            let mut property = self.parse_object_binding_property_name()?;
            let shorthand = matches!(
                &property,
                ObjectBindingPropertyKey::Fixed {
                    shorthand: Some(_),
                    ..
                }
            );
            if !shorthand {
                self.advance()?;
            }

            let computed_key_is_canonical =
                self.emit_object_binding_exclusion(&mut property, excluded)?;
            let nested_pattern = if shorthand {
                None
            } else {
                self.nested_binding_pattern_kind(Punctuator::RightBrace)
            };
            if let Some(pattern) = nested_pattern {
                let prop_val = self.emit_nested_object_property_value(source, &property)?;
                self.parse_nested_assignment_element(pattern, false, prop_val)?;
            } else {
                self.parse_object_assignment_leaf(source, property, computed_key_is_canonical)?;
            }

            if self.is_punctuator(Punctuator::RightBrace) {
                break;
            }
            self.expect_punctuator(Punctuator::Comma)?;
        }

        self.expect_punctuator(Punctuator::RightBrace)?;
        self.anonymous_function_definition = None;
        Ok(())
    }

    fn parse_object_assignment_leaf(
        &mut self,
        source: VReg,
        property: ObjectBindingPropertyKey<'source>,
        computed_key_is_canonical: bool,
    ) -> Result<(), Error> {
        let (fixed_key, computed_key, property_span, shorthand) = match property {
            ObjectBindingPropertyKey::Fixed {
                key,
                token,
                shorthand,
            } => (
                Some(key),
                None,
                token.span,
                shorthand.map(|identifier| (token, identifier)),
            ),
            ObjectBindingPropertyKey::Computed { key, span } => (None, Some(key), span, None),
        };

        let computed_key = if let Some(raw_key) = computed_key {
            if computed_key_is_canonical {
                Some(raw_key)
            } else {
                let (_, key) = self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::ToPropKey,
                        src: raw_key,
                    },
                    Some(source_offset(property_span)?),
                );
                Some(key)
            }
        } else {
            None
        };

        let target = if let Some((token, identifier)) = shorthand {
            self.prepare_shorthand_assignment_reference(token, identifier)?
        } else {
            self.parse_destructuring_assignment_reference()?
        };
        let inferred_name = target.inferred_name();
        let target_site = target.site()?;

        let prop_val = if let Some(key) = fixed_key {
            let key = self.add_constant(HirConstant::Primitive(Value::String(key)))?;
            self.emit_val_op_at(
                HirOp::GetField {
                    obj: source,
                    name: key,
                },
                Some(target_site),
            )
            .1
        } else {
            let key = computed_key.expect("computed property has key");
            self.emit_val_op_at(HirOp::GetElem { obj: source, key }, Some(target_site))
                .1
        };

        let val = self.emit_default_value(prop_val, inferred_name)?;
        self.emit_destructuring_assignment_put(target, val)
    }

    fn prepare_shorthand_assignment_reference(
        &mut self,
        token: Token<'source>,
        identifier: Identifier<'source>,
    ) -> Result<DestructuringAssignmentReference, Error> {
        self.validate_identifier(
            &identifier,
            token.span,
            self.current_ir().strict,
            IdentifierContext::Reference,
        )?;
        if self.current_ir().strict
            && matches!(
                self.identifier_text(&identifier).as_ref(),
                "eval" | "arguments"
            )
        {
            return Err(self.syntax_here("invalid destructuring target"));
        }

        let scope = self.current_ir().context.current_scope;
        let reference = IdentifierReference {
            name: self.intern_identifier(&identifier),
            span: token.span,
            scope,
        };
        Ok(DestructuringAssignmentReference::Identifier(reference))
    }

    fn parse_object_assignment_rest(
        &mut self,
        source: VReg,
        excluded: Option<VReg>,
    ) -> Result<(), Error> {
        self.advance()?;
        let target = self.parse_destructuring_assignment_reference()?;
        if !self.is_punctuator(Punctuator::RightBrace) {
            return Err(self.syntax_here("assignment rest property must be last"));
        }
        let excluded = excluded.ok_or_else(|| {
            Error::internal("object rest assignment was absent from its pattern skip-scan")
        })?;

        let target_site = target.site()?;
        let (_, rest_obj) = self.emit_val_op_at(HirOp::NewObject(0), None);
        self.emit_void_at(
            HirOp::CopyDataExcluded {
                dst: rest_obj,
                src: source,
                excluded,
            },
            Some(target_site),
        );
        self.emit_destructuring_assignment_put(target, rest_obj)
    }

    /// Consume one already-evaluated value and initialize an ArrayBindingPattern.
    fn parse_array_binding_pattern(
        &mut self,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        site: BindingSite,
        iterable: VReg,
    ) -> Result<(), Error> {
        self.expect_punctuator(Punctuator::LeftBracket)?;
        let outer_region = self.current_region();
        let iter = self.acquire_iter_var()?;
        let iter_region = self.current_ir_mut().hir.push_region(
            outer_region,
            HirRegionKind::Iterator { iter },
            None,
        );
        self.emit_void_at(
            HirOp::IterStart {
                iter,
                iterable,
                generic: false,
            },
            None,
        );
        let iter_bb = self.alloc_block_in(iter_region);
        self.seal_with_goto(iter_bb, &[]);
        self.switch_to_block(iter_bb);
        self.push_destructuring_iterator_control(outer_region, iter);

        while !self.is_punctuator(Punctuator::RightBracket) {
            let is_rest = self.consume_punctuator(Punctuator::Ellipsis)?;
            let object_binding_span = self.current().span;
            let object_binding_follow = self
                .is_punctuator(Punctuator::LeftBrace)
                .then(|| self.object_binding_following_token())
                .flatten();
            let object_binding = object_binding_follow.as_ref().is_some_and(|token| {
                matches!(
                    token.kind,
                    TokenKind::Punctuator(
                        Punctuator::Comma | Punctuator::Equal | Punctuator::RightBracket
                    )
                )
            });
            if object_binding {
                if is_rest
                    && object_binding_follow.as_ref().is_some_and(|token| {
                        matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal))
                    })
                {
                    return Err(Error::syntax(
                        "rest element cannot have a default value",
                        object_binding_span,
                    ));
                }
                let elem = if is_rest {
                    self.emit_array_rest(iter, None)?
                } else {
                    let done_dst = self.current_ir_mut().hir.fresh_vreg();
                    self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, None)
                        .1
                };
                self.parse_nested_binding_element(
                    declaration,
                    is_const,
                    site,
                    is_rest,
                    BindingPatternKind::Object,
                    elem,
                )?;

                if self.is_punctuator(Punctuator::RightBracket) {
                    break;
                }
                if is_rest {
                    return Err(self.syntax_here("rest element must be the last one"));
                }
                self.expect_punctuator(Punctuator::Comma)?;
                continue;
            }

            let nested_array_span = self.current().span;
            let nested_array_follow = self
                .is_punctuator(Punctuator::LeftBracket)
                .then(|| self.array_binding_following_token())
                .flatten();
            let is_nested_array = nested_array_follow.as_ref().is_some_and(|token| {
                matches!(
                    token.kind,
                    TokenKind::Punctuator(
                        Punctuator::Comma | Punctuator::Equal | Punctuator::RightBracket
                    )
                )
            });
            if is_nested_array {
                if is_rest
                    && nested_array_follow.as_ref().is_some_and(|token| {
                        matches!(token.kind, TokenKind::Punctuator(Punctuator::Equal))
                    })
                {
                    return Err(Error::syntax(
                        "rest element cannot have a default value",
                        nested_array_span,
                    ));
                }
                let elem = if is_rest {
                    self.emit_array_rest(iter, None)?
                } else {
                    let done_dst = self.current_ir_mut().hir.fresh_vreg();
                    self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, None)
                        .1
                };
                self.parse_nested_binding_element(
                    declaration,
                    is_const,
                    site,
                    is_rest,
                    BindingPatternKind::Array,
                    elem,
                )?;

                if self.is_punctuator(Punctuator::RightBracket) {
                    break;
                }
                if is_rest {
                    return Err(self.syntax_here("rest element must be the last one"));
                }
                self.expect_punctuator(Punctuator::Comma)?;
                continue;
            }

            if !is_rest && self.consume_punctuator(Punctuator::Comma)? {
                let done_dst = self.current_ir_mut().hir.fresh_vreg();
                let _ = self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, None);
                continue;
            }

            let token = *self.current();
            let TokenKind::Identifier(identifier) = token.kind else {
                if is_rest
                    && matches!(
                        token.kind,
                        TokenKind::Punctuator(Punctuator::Comma | Punctuator::RightBracket)
                    )
                {
                    return Err(Error::syntax("missing binding pattern...", token.span));
                }
                return Err(Error::syntax("invalid destructuring target", token.span));
            };
            if identifier.escaped_reserved_word {
                return Err(Error::syntax("invalid destructuring target", token.span));
            }
            self.validate_identifier_reservation(
                &identifier,
                token.span,
                self.current_ir().strict,
                IdentifierContext::Variable,
            )?;
            let invalid_lexical_let = declaration == ForAssignmentDeclaration::Lexical
                && self.identical_name(&identifier, "let");
            let name = self.intern_identifier(&identifier);
            let strict = self.current_ir().strict;
            self.advance()?;
            if invalid_lexical_let {
                return Err(self.syntax_here("invalid lexical variable name"));
            }
            if strict && matches!(self.names.name(name), "eval" | "arguments") {
                return Err(Error::syntax("invalid destructuring target", token.span));
            }
            match declaration {
                ForAssignmentDeclaration::Lexical => {
                    self.register_lexical_binding(
                        name,
                        token.span,
                        self.current().span,
                        is_const,
                        false,
                    )?;
                }
                ForAssignmentDeclaration::Var => {
                    if site == BindingSite::Parameter {
                        self.register_pattern_parameter_binding(name, token.span, token.span)?;
                    } else {
                        self.register_var_binding(name, token.span, self.current().span)?;
                    }
                }
                ForAssignmentDeclaration::Assignment => {
                    unreachable!("array binding declaration was validated before parsing elements")
                }
            }

            let reference_scope = self.current_ir().context.current_scope;
            let parameter_lexical = declaration == ForAssignmentDeclaration::Var
                && site == BindingSite::Parameter
                && self.current_ir().parameter_scope.is_some();
            let val = if is_rest {
                self.emit_array_rest(iter, None)?
            } else {
                let done_dst = self.current_ir_mut().hir.fresh_vreg();
                let (_, elem) = self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, None);
                self.emit_default_value(elem, Some(name))?
            };
            let access = if declaration == ForAssignmentDeclaration::Var && !parameter_lexical {
                IdentAccess::Put
            } else {
                IdentAccess::Initialize
            };
            self.emit_ident_write(name, token.span, reference_scope, access, val, None)?;

            if self.is_punctuator(Punctuator::RightBracket) {
                break;
            }
            if is_rest {
                return Err(self.syntax_here("rest element must be the last one"));
            }
            self.expect_punctuator(Punctuator::Comma)?;
        }

        self.expect_punctuator(Punctuator::RightBracket)?;
        let close_bb = self.alloc_block_in(outer_region);
        self.seal_with_goto(close_bb, &[]);
        self.switch_to_block(close_bb);
        self.emit_void_at(HirOp::IterClose(iter), None);
        self.pop_destructuring_iterator_control()?;
        self.release_iter_var(iter);
        Ok(())
    }

    /// Consume one already-evaluated value and initialize an ObjectBindingPattern.
    fn parse_object_binding_pattern(
        &mut self,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        site: BindingSite,
        val: VReg,
    ) -> Result<(), Error> {
        let pattern_span = self.current().span;
        let has_rest = self.object_binding_has_rest();
        self.expect_punctuator(Punctuator::LeftBrace)?;
        let to_obj_site = if site == BindingSite::Catch {
            None
        } else {
            Some(source_offset(pattern_span)?)
        };
        let (_, source) = self.emit_val_op_at(
            HirOp::Unary {
                op: UnaryOp::ToObject,
                src: val,
            },
            to_obj_site,
        );
        let excluded = if has_rest {
            Some(self.emit_val_op_at(HirOp::NewObject(0), None).1)
        } else {
            None
        };

        while !self.is_punctuator(Punctuator::RightBrace) {
            if self.is_punctuator(Punctuator::Ellipsis) {
                self.parse_object_binding_rest(declaration, is_const, site, source, excluded)?;
                break;
            }

            let mut property = self.parse_object_binding_property_name()?;
            let shorthand = matches!(
                &property,
                ObjectBindingPropertyKey::Fixed {
                    shorthand: Some(_),
                    ..
                }
            );
            if !shorthand {
                self.advance()?;
            }

            let computed_key_is_canonical =
                self.emit_object_binding_exclusion(&mut property, excluded)?;

            let nested_pattern = if shorthand {
                None
            } else {
                self.nested_binding_pattern_kind(Punctuator::RightBrace)
            };
            if let Some(pattern) = nested_pattern {
                let prop_val = self.emit_nested_object_property_value(source, &property)?;
                self.parse_nested_binding_element(
                    declaration,
                    is_const,
                    site,
                    false,
                    pattern,
                    prop_val,
                )?;
            } else {
                self.parse_object_binding_leaf(
                    source,
                    property,
                    declaration,
                    is_const,
                    site,
                    computed_key_is_canonical,
                )?;
            }

            if self.is_punctuator(Punctuator::RightBrace) {
                break;
            }
            self.expect_punctuator(Punctuator::Comma)?;
        }

        self.expect_punctuator(Punctuator::RightBrace)?;
        Ok(())
    }

    /// Add one already-evaluated property name to the exclusion object. For
    /// computed names this is also the single observable `ToPropertyKey`
    /// conversion shared by exclusion and the following Get.
    fn emit_object_binding_exclusion(
        &mut self,
        property: &mut ObjectBindingPropertyKey<'source>,
        excluded: Option<VReg>,
    ) -> Result<bool, Error> {
        let Some(excluded) = excluded else {
            return Ok(false);
        };

        match property {
            ObjectBindingPropertyKey::Fixed { key, token, .. } => {
                let (_, null_v) = self.emit_val_op_at(HirOp::Null, None);
                let key_const =
                    self.add_constant(HirConstant::Primitive(Value::String(key.clone())))?;
                self.emit_void_at(
                    HirOp::DefineField {
                        obj: excluded,
                        name: key_const,
                        val: null_v,
                    },
                    Some(source_offset(token.span)?),
                );
                Ok(false)
            }
            ObjectBindingPropertyKey::Computed { key, span } => {
                let (_, canon) = self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::ToPropKey,
                        src: *key,
                    },
                    Some(source_offset(*span)?),
                );
                *key = canon;
                let (_, null_v) = self.emit_val_op_at(HirOp::Null, None);
                self.emit_void_at(
                    HirOp::DefineElem {
                        obj: excluded,
                        key: canon,
                        val: null_v,
                    },
                    None,
                );
                Ok(true)
            }
        }
    }

    fn parse_object_binding_property_name(
        &mut self,
    ) -> Result<ObjectBindingPropertyKey<'source>, Error> {
        let token = *self.current();
        match token.kind {
            TokenKind::Identifier(identifier) => {
                let key = JsString::try_from_utf8(&self.identifier_text(&identifier))?;
                self.advance()?;
                let shorthand = (!identifier.escaped_reserved_word
                    && !self.is_punctuator(Punctuator::Colon))
                .then_some(identifier);
                Ok(ObjectBindingPropertyKey::Fixed {
                    key,
                    token,
                    shorthand,
                })
            }
            TokenKind::Keyword(keyword) => {
                self.advance()?;
                Ok(ObjectBindingPropertyKey::Fixed {
                    key: JsString::from_static(keyword.as_str()),
                    token,
                    shorthand: None,
                })
            }
            TokenKind::String(string) => {
                if self.current_ir().strict && string.has_legacy_octal_escape {
                    return Err(Error::syntax(
                        "legacy octal escapes are forbidden in strict mode",
                        token.span,
                    ));
                }
                self.advance()?;
                Ok(ObjectBindingPropertyKey::Fixed {
                    key: self.decode_string_literal(token.span)?,
                    token,
                    shorthand: None,
                })
            }
            TokenKind::Number(number) => {
                if self.current_ir().strict
                    && matches!(
                        number.kind,
                        NumberKind::LegacyOctal | NumberKind::LegacyDecimal
                    )
                {
                    return Err(Error::syntax(
                        "legacy leading-zero numeric literals are forbidden in strict mode",
                        token.span,
                    ));
                }
                self.advance()?;
                let key = parse_number(&number)
                    .map_err(|message| Error::syntax(message, token.span))?
                    .to_js_string()?;
                Ok(ObjectBindingPropertyKey::Fixed {
                    key,
                    token,
                    shorthand: None,
                })
            }
            TokenKind::Punctuator(Punctuator::LeftBracket) => {
                self.advance_expression_start()?;
                self.parse_assignment_allow_in()?;
                let key = self.pop_val()?;
                self.anonymous_function_definition = None;
                self.expect_punctuator(Punctuator::RightBracket)?;
                Ok(ObjectBindingPropertyKey::Computed {
                    key,
                    span: token.span,
                })
            }
            TokenKind::PrivateIdentifier(_) => {
                Err(Error::syntax("invalid property name", token.span))
            }
            _ => Err(Error::syntax("invalid property name", token.span)),
        }
    }

    fn nested_binding_pattern_kind(&self, closing: Punctuator) -> Option<BindingPatternKind> {
        let (pattern, following) = if self.is_punctuator(Punctuator::LeftBracket) {
            (
                BindingPatternKind::Array,
                self.array_binding_following_token(),
            )
        } else if self.is_punctuator(Punctuator::LeftBrace) {
            (
                BindingPatternKind::Object,
                self.object_binding_following_token(),
            )
        } else {
            return None;
        };
        let following = following?;
        match following.kind {
            TokenKind::Punctuator(Punctuator::Comma | Punctuator::Equal) => Some(pattern),
            TokenKind::Punctuator(punctuator) if punctuator == closing => Some(pattern),
            _ => None,
        }
    }

    fn emit_nested_object_property_value(
        &mut self,
        source: VReg,
        property: &ObjectBindingPropertyKey<'source>,
    ) -> Result<VReg, Error> {
        let val = match property {
            ObjectBindingPropertyKey::Fixed { key, token, .. } => {
                let key = self.add_constant(HirConstant::Primitive(Value::String(key.clone())))?;
                self.emit_val_op_at(
                    HirOp::GetField {
                        obj: source,
                        name: key,
                    },
                    Some(source_offset(token.span)?),
                )
                .1
            }
            ObjectBindingPropertyKey::Computed { key, span } => {
                self.emit_val_op_at(
                    HirOp::GetElem {
                        obj: source,
                        key: *key,
                    },
                    Some(source_offset(*span)?),
                )
                .1
            }
        };
        self.anonymous_function_definition = None;
        Ok(val)
    }

    fn parse_object_binding_leaf(
        &mut self,
        source: VReg,
        property: ObjectBindingPropertyKey<'source>,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        site: BindingSite,
        computed_key_is_canonical: bool,
    ) -> Result<(), Error> {
        let (fixed_key, computed_key, property_span, shorthand) = match property {
            ObjectBindingPropertyKey::Fixed {
                key,
                token,
                shorthand,
            } => (
                Some(key),
                None,
                token.span,
                shorthand.map(|identifier| (token, identifier)),
            ),
            ObjectBindingPropertyKey::Computed { key, span } => (None, Some(key), span, None),
        };

        let shorthand_binding = shorthand.is_some();
        let (token, identifier) = if let Some(binding) = shorthand {
            binding
        } else {
            let token = *self.current();
            let TokenKind::Identifier(identifier) = token.kind else {
                return Err(Error::syntax("invalid destructuring target", token.span));
            };
            self.advance()?;
            (token, identifier)
        };
        if identifier.escaped_reserved_word {
            return Err(Error::syntax("invalid destructuring target", token.span));
        }
        self.validate_identifier_reservation(
            &identifier,
            token.span,
            self.current_ir().strict,
            IdentifierContext::Variable,
        )?;
        let invalid_lexical_let = declaration == ForAssignmentDeclaration::Lexical
            && self.identical_name(&identifier, "let");
        if invalid_lexical_let {
            return Err(self.syntax_here("invalid lexical variable name"));
        }
        let name = self.intern_identifier(&identifier);
        if self.current_ir().strict && matches!(self.names.name(name), "eval" | "arguments") {
            let span = if shorthand_binding {
                self.current().span
            } else {
                token.span
            };
            return Err(Error::syntax("invalid destructuring target", span));
        }
        match declaration {
            ForAssignmentDeclaration::Lexical => self.register_lexical_binding(
                name,
                token.span,
                self.current().span,
                is_const,
                false,
            )?,
            ForAssignmentDeclaration::Var => {
                if site == BindingSite::Parameter {
                    let conflict_span = if shorthand_binding {
                        self.current().span
                    } else {
                        token.span
                    };
                    self.register_pattern_parameter_binding(name, token.span, conflict_span)?;
                } else {
                    self.register_var_binding(name, token.span, self.current().span)?;
                }
            }
            ForAssignmentDeclaration::Assignment => {
                unreachable!("object binding declaration was validated before parsing properties")
            }
        }

        let reference_scope = self.current_ir().context.current_scope;
        let parameter_lexical = declaration == ForAssignmentDeclaration::Var
            && site == BindingSite::Parameter
            && self.current_ir().parameter_scope.is_some();

        let prop_val = if let Some(key) = fixed_key {
            let key = self.add_constant(HirConstant::Primitive(Value::String(key)))?;
            self.emit_val_op_at(
                HirOp::GetField {
                    obj: source,
                    name: key,
                },
                Some(source_offset(property_span)?),
            )
            .1
        } else {
            let raw_key = computed_key.expect("computed property has key");
            let key = if computed_key_is_canonical {
                raw_key
            } else {
                self.emit_val_op_at(
                    HirOp::Unary {
                        op: UnaryOp::ToPropKey,
                        src: raw_key,
                    },
                    None,
                )
                .1
            };
            self.emit_val_op_at(
                HirOp::GetElem { obj: source, key },
                Some(source_offset(property_span)?),
            )
            .1
        };

        let val = self.emit_default_value(prop_val, Some(name))?;
        let access = if declaration == ForAssignmentDeclaration::Var && !parameter_lexical {
            IdentAccess::Put
        } else {
            IdentAccess::Initialize
        };
        self.emit_ident_write(name, token.span, reference_scope, access, val, None)?;
        if shorthand_binding {
            self.anonymous_function_definition = None;
        }
        Ok(())
    }

    fn parse_object_binding_rest(
        &mut self,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        site: BindingSite,
        source: VReg,
        excluded: Option<VReg>,
    ) -> Result<(), Error> {
        let rest_span = self.current().span;
        self.advance()?;
        let token = *self.current();
        let TokenKind::Identifier(identifier) = token.kind else {
            return Err(Error::syntax("invalid destructuring target", token.span));
        };
        if identifier.escaped_reserved_word {
            return Err(Error::syntax("invalid destructuring target", token.span));
        }
        let name = self.intern_identifier(&identifier);
        self.validate_identifier_reservation(
            &identifier,
            token.span,
            self.current_ir().strict,
            IdentifierContext::Variable,
        )?;
        if self.current_ir().strict && matches!(self.names.name(name), "eval" | "arguments") {
            return Err(Error::syntax("invalid destructuring target", token.span));
        }
        self.advance()?;
        if !self.is_punctuator(Punctuator::RightBrace) {
            return Err(self.syntax_here("assignment rest property must be last"));
        }
        if declaration == ForAssignmentDeclaration::Lexical && self.names.name(name) == "let" {
            return Err(self.syntax_here("invalid lexical variable name"));
        }
        match declaration {
            ForAssignmentDeclaration::Lexical => self.register_lexical_binding(
                name,
                token.span,
                self.current().span,
                is_const,
                false,
            )?,
            ForAssignmentDeclaration::Var => {
                if site == BindingSite::Parameter {
                    self.register_pattern_parameter_binding(name, token.span, token.span)?;
                } else {
                    self.register_var_binding(name, token.span, self.current().span)?;
                }
            }
            ForAssignmentDeclaration::Assignment => {
                unreachable!("object binding declaration was validated before parsing rest")
            }
        }
        let excluded = excluded.ok_or_else(|| {
            Error::internal("object rest binding was absent from its pattern skip-scan")
        })?;

        let reference_scope = self.current_ir().context.current_scope;
        let parameter_lexical = declaration == ForAssignmentDeclaration::Var
            && site == BindingSite::Parameter
            && self.current_ir().parameter_scope.is_some();
        let (_, rest_obj) = self.emit_val_op_at(HirOp::NewObject(0), None);
        self.emit_void_at(
            HirOp::CopyDataExcluded {
                dst: rest_obj,
                src: source,
                excluded,
            },
            Some(source_offset(rest_span)?),
        );
        let access = if declaration == ForAssignmentDeclaration::Var && !parameter_lexical {
            IdentAccess::Put
        } else {
            IdentAccess::Initialize
        };
        self.emit_ident_write(name, token.span, reference_scope, access, rest_obj, None)?;
        Ok(())
    }

    fn parse_nested_binding_element(
        &mut self,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        site: BindingSite,
        is_rest: bool,
        pattern: BindingPatternKind,
        val: VReg,
    ) -> Result<(), Error> {
        if is_rest {
            self.parse_binding_pattern(pattern, declaration, is_const, site, val)?;
            if self.is_punctuator(Punctuator::Equal) {
                return Err(self.syntax_here("rest element cannot have a default value"));
            }
            return Ok(());
        }

        let entry_bb = self.current_block();
        let assign_bb = self.alloc_block();
        let elem_val = self.current_ir_mut().hir.add_block_param(assign_bb);
        let init_bb = self.alloc_block();
        let done_bb = self.alloc_block();

        let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
        let (_, is_undef) = self.emit_val_op_at(
            HirOp::Compare {
                op: CmpOp::StrictEq,
                lhs: val,
                rhs: undef,
            },
            None,
        );
        let else_args = self.current_ir_mut().hir.push_args(&[val]);
        self.terminate(
            HirTerminator::Branch {
                cond: is_undef,
                then_block: init_bb,
                then_args: VRegRange::EMPTY,
                else_block: assign_bb,
                else_args,
            },
            None,
        );

        self.switch_to_block(assign_bb);
        self.parse_binding_pattern(pattern, declaration, is_const, site, elem_val)?;
        self.seal_with_goto(done_bb, &[]);

        if self.consume_punctuator(Punctuator::Equal)? {
            self.switch_to_block(init_bb);
            self.parse_assignment_allow_in()?;
            let def_val = self.pop_val()?;
            self.anonymous_function_definition = None;
            self.seal_with_goto(assign_bb, &[def_val]);
        } else if !self.is_summary() {
            let args = self.current_ir_mut().hir.push_args(&[val]);
            self.current_ir_mut().hir.blocks[entry_bb.index()].term = HirTerminator::Goto {
                target: assign_bb,
                args,
            };
        }

        self.switch_to_block(done_bb);
        Ok(())
    }

    fn parse_binding_pattern(
        &mut self,
        pattern: BindingPatternKind,
        declaration: ForAssignmentDeclaration,
        is_const: bool,
        site: BindingSite,
        val: VReg,
    ) -> Result<(), Error> {
        match pattern {
            BindingPatternKind::Array => {
                self.parse_array_binding_pattern(declaration, is_const, site, val)
            }
            BindingPatternKind::Object => {
                self.parse_object_binding_pattern(declaration, is_const, site, val)
            }
        }
    }

    /// Drain the active iterator into a fresh Array.
    fn emit_array_rest(
        &mut self,
        iter: IterVar,
        site: Option<SourceOffset>,
    ) -> Result<VReg, Error> {
        let (_, arr) = self.emit_val_op_at(HirOp::NewArray(VRegRange::EMPTY), None);
        let (_, zero) = self.emit_val_op_at(HirOp::ConstInt(0), None);
        let loop_bb = self.alloc_block();
        let idx = self.current_ir_mut().hir.add_block_param(loop_bb);
        let body_bb = self.alloc_block();
        let done_bb = self.alloc_block();

        self.seal_with_goto(loop_bb, &[zero]);

        self.switch_to_block(loop_bb);
        let done_dst = self.current_ir_mut().hir.fresh_vreg();
        let (_, val) = self.emit_val_op_at(HirOp::IterNext { iter, done_dst }, site);
        self.terminate(
            HirTerminator::Branch {
                cond: done_dst,
                then_block: done_bb,
                then_args: VRegRange::EMPTY,
                else_block: body_bb,
                else_args: VRegRange::EMPTY,
            },
            None,
        );

        self.switch_to_block(body_bb);
        self.emit_void_at(
            HirOp::DefineElem {
                obj: arr,
                key: idx,
                val,
            },
            None,
        );
        let (_, next_idx) = self.emit_val_op_at(
            HirOp::Unary {
                op: UnaryOp::Inc,
                src: idx,
            },
            None,
        );
        self.seal_with_goto(loop_bb, &[next_idx]);

        self.switch_to_block(done_bb);
        Ok(arr)
    }
}
