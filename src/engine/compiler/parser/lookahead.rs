//! Memoized clone-lexer lookahead for non-committing parser probes.
//!
//! Every probe clones the committed lexer and rescans forward. The same
//! `(offset, goal, context)` scan is requested by several probes: a `for` head
//! is scanned once to select the classic form and again to pick `in`/`of`, and
//! a parenthesized parameter list is scanned by the arrow probe, the
//! formal-parameter pre-scan and the bound-name counter. `LookaheadCache`
//! memoizes those scans, so a probe asks for the token at its current lexer
//! position first and only rescans on a miss.
//!
//! Scanning is a pure function of `(source, offset, goal, context)`, so a cache
//! entry never becomes semantically wrong. The committed path consults the same
//! cache before scanning, so a token a probe already scanned is not lexed
//! twice. Invalidation only bounds memory and drops regions the parser has
//! already committed past; the cache is capped and front-compacts so a probe
//! that scans an arbitrarily long region cannot make parsing quadratic.

use crate::engine::compiler::arrow::DeclinedArrow;
use crate::engine::compiler::destructuring::{BindingPatternScan, ParenthesizedParameterScan};
use crate::engine::compiler::hir::FunctionId;
use crate::engine::compiler::hir::VReg;
use crate::engine::compiler::hir::outline::{ForHeadHint, LookaheadBoolHint};
use crate::engine::compiler::lexer::LexContext;
use crate::engine::compiler::lexer::LexError;
use crate::engine::compiler::lexer::Lexer;
use crate::engine::compiler::lexer::LexicalGoal;
use crate::engine::compiler::lexer::Punctuator;
use crate::engine::compiler::lexer::Token;
use crate::engine::compiler::parser::context::ForHeadDelimiter;
use crate::engine::compiler::parser::context::ForIterationKind;
use crate::engine::compiler::parser::context::Parser;
use oxide_core::FxHashMap;
use std::cell::{Cell, RefCell};

/// Upper bound on memoized entries. A probe that scans a giant region (say a
/// whole array literal looking for its initializer) stops caching past this
/// point and the commit path falls back to scanning, which bounds memory and
/// keeps front invalidation cheap.
const MAX_ENTRIES: usize = 8 * 1024;
/// Compact the invalidated prefix once it is at least this large and no
/// smaller than the live region, keeping `invalidate_before` amortized O(1).
const COMPACT_MIN_PREFIX: usize = 64;
const MAX_PARENTHESIS_SUMMARIES: usize = 1024;
const MAX_SUMMARY_BOOL_HINTS: usize = 8192;
const MAX_SUMMARY_FOR_HEAD_HINTS: usize = 2048;

#[derive(Default)]
pub(in crate::engine::compiler) struct LookaheadCache<'source> {
    entries: Vec<LookaheadEntry<'source>>,
    /// `entries[..base]` are invalidated and await compaction.
    base: usize,
    /// Probes and committed parsing usually consume consecutive entries.
    /// Remember the last hit so those scans do not binary-search the entire
    /// window for every token. This is only a hint; every hit checks its key.
    cursor: Cell<usize>,
    /// Complete nested cover-grammar probes can be reused when real parsing
    /// reaches the same parentheses. Failed/depth-limited probes are never
    /// recorded. Context is checked because yield/await affect tokenization.
    parentheses: FxHashMap<usize, (LexContext, bool)>,
    parentheses_pruned_at: Option<usize>,
    /// The arrow probe that declined at the first token of the
    /// AssignmentExpression being parsed (`arrow.rs`).
    pub(in crate::engine::compiler) declined_arrow: Option<DeclinedArrow<'source>>,
    // One result per probe family is enough for adjacent grammar consumers.
    // These bounded summaries are pure functions of offset/context and never
    // evict token entries or grow with source length.
    pub(in crate::engine::compiler) binding_scan: Option<BindingScanMemo<'source>>,
    pub(in crate::engine::compiler) parameter_scan:
        Option<(usize, LexContext, Option<ParenthesizedParameterScan>)>,
    pub(in crate::engine::compiler) iteration_hint:
        Option<(usize, LexContext, Option<ForIterationKind>)>,
    /// Empty delimiter stacks for the next probes; see [`DelimiterStack`].
    delimiter_stacks: Vec<Vec<ForHeadDelimiter>>,
    /// Reusable LIFO scratch stack for call/construct argument `VReg`s.
    pub(in crate::engine::compiler) call_args_scratch: Vec<VReg>,
    /// Compilation-wide count of RegExp literals cached during Pass 1.
    pub(in crate::engine::compiler) regexp_cache_entries: usize,
    /// Compilation-wide pattern bytes cached during Pass 1.
    pub(in crate::engine::compiler) regexp_cache_pattern_bytes: usize,
    /// Pass-1 boolean lookahead decisions (`(...) =>`, `{...}=`, `[...]=`) accumulated across the unit.
    pub(in crate::engine::compiler) summary_bool_hints: Vec<(FunctionId, LookaheadBoolHint)>,
    /// Pass-1 `for`-head decisions accumulated across the unit.
    pub(in crate::engine::compiler) summary_for_head_hints: Vec<(FunctionId, ForHeadHint)>,
    /// Per-function Pass-1 boolean lookahead hints reused in Pass 2.
    pub(in crate::engine::compiler) pass2_bool_hints: Vec<LookaheadBoolHint>,
    pass2_bool_cursor: Cell<usize>,
    /// Per-function Pass-1 `for`-head hints reused in Pass 2.
    pub(in crate::engine::compiler) pass2_for_head_hints: Vec<ForHeadHint>,
    pass2_for_head_cursor: Cell<usize>,
}

/// A probe's delimiter stack, taken from the cache's spare stacks and
/// returned to them when dropped.
pub(in crate::engine::compiler) struct DelimiterStack<'parser, 'source> {
    cache: &'parser RefCell<LookaheadCache<'source>>,
    stack: Vec<ForHeadDelimiter>,
}

impl std::ops::Deref for DelimiterStack<'_, '_> {
    type Target = Vec<ForHeadDelimiter>;

    fn deref(&self) -> &Self::Target {
        &self.stack
    }
}

impl std::ops::DerefMut for DelimiterStack<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.stack
    }
}

impl Drop for DelimiterStack<'_, '_> {
    fn drop(&mut self) {
        let mut stack = std::mem::take(&mut self.stack);
        stack.clear();
        if let Ok(mut cache) = self.cache.try_borrow_mut() {
            cache.delimiter_stacks.push(stack);
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::engine::compiler) struct BindingScanMemo<'source> {
    pub(in crate::engine::compiler) start: usize,
    pub(in crate::engine::compiler) context: LexContext,
    pub(in crate::engine::compiler) opening: Punctuator,
    pub(in crate::engine::compiler) scan: Option<BindingPatternScan<'source>>,
    pub(in crate::engine::compiler) assignment_seen: bool,
}

struct LookaheadEntry<'source> {
    start: usize,
    goal: LexicalGoal,
    context: LexContext,
    token: Token<'source>,
}

impl<'source> LookaheadCache<'source> {
    fn active(&self) -> &[LookaheadEntry<'source>] {
        &self.entries[self.base..]
    }

    fn peek(
        &self,
        start: usize,
        goal: LexicalGoal,
        context: LexContext,
    ) -> Option<&Token<'source>> {
        let active = self.active();
        if start < active.first()?.start || start > active.last()?.start {
            return None;
        }
        let key = (start, goal, context);
        for index in [
            self.cursor.get().saturating_add(1),
            self.cursor.get(),
            self.base,
        ] {
            if index < self.base {
                continue;
            }
            if let Some(entry) = self.entries.get(index)
                && (entry.start, entry.goal, entry.context) == key
            {
                self.cursor.set(index);
                return Some(&entry.token);
            }
        }
        let index = self
            .active()
            .binary_search_by(|entry| (entry.start, entry.goal, entry.context).cmp(&key))
            .ok()?;
        self.cursor.set(self.base + index);
        Some(&self.active()[index].token)
    }

    fn insert(
        &mut self,
        start: usize,
        goal: LexicalGoal,
        context: LexContext,
        token: Token<'source>,
    ) {
        if self.active().len() >= MAX_ENTRIES {
            return;
        }
        let key = (start, goal, context);
        let entry = LookaheadEntry {
            start,
            goal,
            context,
            token,
        };
        if self
            .active()
            .last()
            .is_none_or(|entry| (entry.start, entry.goal, entry.context) < key)
        {
            // Sequential probes append. Vec::insert still shifts its suffix
            // even for an append, so keep that operation off this hot path.
            self.entries.push(entry);
            self.cursor.set(self.entries.len() - 1);
        } else {
            let index = self.base
                + self
                    .active()
                    .partition_point(|entry| (entry.start, entry.goal, entry.context) < key);
            self.entries.insert(index, entry);
            self.cursor.set(index);
        }
    }

    /// Drops entries that start at or after `start`, used when a goal or
    /// context change makes that whole suffix stale.
    fn invalidate_from(&mut self, start: usize) {
        if start == 0 {
            self.entries.clear();
            self.base = 0;
            self.cursor.set(0);
            return;
        }
        let kept = self.active().partition_point(|entry| entry.start < start);
        self.entries.truncate(self.base + kept);
    }

    /// Drops entries that start before `start`, keeping only the region the
    /// parser has not committed past.
    fn invalidate_before(&mut self, start: usize) {
        if self
            .active()
            .first()
            .is_none_or(|entry| entry.start >= start)
        {
            return;
        }
        self.base += if self
            .active()
            .get(1)
            .is_none_or(|entry| entry.start >= start)
        {
            1
        } else {
            self.active().partition_point(|entry| entry.start < start)
        };
        if self.base >= COMPACT_MIN_PREFIX && self.base >= self.entries.len() - self.base {
            self.cursor.update(|value| value.saturating_sub(self.base));
            self.entries.drain(..self.base);
            self.base = 0;
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len() - self.base
    }
}

impl<'source> Parser<'source> {
    /// An empty delimiter stack for a probe.
    pub(in crate::engine::compiler) fn delimiter_stack(&self) -> DelimiterStack<'_, 'source> {
        let stack = self
            .lookahead
            .try_borrow_mut()
            .ok()
            .and_then(|mut cache| cache.delimiter_stacks.pop())
            .unwrap_or_default();
        DelimiterStack {
            cache: &self.lookahead,
            stack,
        }
    }

    pub(in crate::engine::compiler) fn lookup_pass2_bool_hint(
        &self,
        start: usize,
        context: LexContext,
    ) -> Option<bool> {
        let start_u32 = u32::try_from(start).ok()?;
        let cache = self.lookahead.borrow();
        let hints = &cache.pass2_bool_hints;
        if hints.is_empty() {
            return None;
        }
        let cursor = cache.pass2_bool_cursor.get();
        if let Some(hint) = hints.get(cursor)
            && hint.start == start_u32
            && hint.context == context
        {
            cache.pass2_bool_cursor.set(cursor + 1);
            return Some(hint.result);
        }
        let idx = hints.partition_point(|h| h.start < start_u32);
        let mut i = idx;
        while let Some(hint) = hints.get(i) {
            if hint.start != start_u32 {
                break;
            }
            if hint.context == context {
                cache.pass2_bool_cursor.set(i + 1);
                return Some(hint.result);
            }
            i += 1;
        }
        None
    }

    pub(in crate::engine::compiler) fn record_summary_bool_hint(
        &self,
        start: usize,
        context: LexContext,
        result: bool,
    ) {
        if !self.is_summary() {
            return;
        }
        let Ok(start_u32) = u32::try_from(start) else {
            return;
        };
        let mut cache = self.lookahead.borrow_mut();
        if cache.summary_bool_hints.len() < MAX_SUMMARY_BOOL_HINTS {
            cache.summary_bool_hints.push((
                self.current_function,
                LookaheadBoolHint {
                    start: start_u32,
                    context,
                    result,
                },
            ));
        }
    }

    pub(in crate::engine::compiler) fn cached_parenthesized_arrow(
        &self,
        start: usize,
    ) -> Option<bool> {
        let context = self.lexer.context();
        if let Some(result) = self.lookup_pass2_bool_hint(start, context) {
            return Some(result);
        }
        self.lookahead
            .borrow()
            .parentheses
            .get(&start)
            .filter(|(cached_context, _)| *cached_context == context)
            .map(|(_, arrow)| *arrow)
    }

    pub(in crate::engine::compiler) fn cache_parenthesized_arrow(&self, start: usize, arrow: bool) {
        let context = self.lexer.context();
        let mut cache = self.lookahead.borrow_mut();
        if self.is_summary()
            && cache.summary_bool_hints.len() < MAX_SUMMARY_BOOL_HINTS
            && let Ok(start_u32) = u32::try_from(start)
        {
            cache.summary_bool_hints.push((
                self.current_function,
                LookaheadBoolHint {
                    start: start_u32,
                    context,
                    result: arrow,
                },
            ));
        }
        if cache.parentheses.len() >= MAX_PARENTHESIS_SUMMARIES {
            let current = self.current().span.start.byte_offset;
            if cache.parentheses_pruned_at != Some(current) {
                cache.parentheses.retain(|offset, _| *offset >= current);
                cache.parentheses_pruned_at = Some(current);
            }
            if cache.parentheses.len() >= MAX_PARENTHESIS_SUMMARIES {
                return;
            }
        }
        cache.parentheses.insert(start, (context, arrow));
    }

    pub(in crate::engine::compiler) fn lookup_pass2_for_head_hint(
        &self,
        paren_start: usize,
        context: LexContext,
    ) -> Option<ForHeadHint> {
        let start_u32 = u32::try_from(paren_start).ok()?;
        let cache = self.lookahead.borrow();
        let hints = &cache.pass2_for_head_hints;
        if hints.is_empty() {
            return None;
        }
        let cursor = cache.pass2_for_head_cursor.get();
        if let Some(hint) = hints.get(cursor)
            && hint.paren_start == start_u32
            && hint.context == context
        {
            cache.pass2_for_head_cursor.set(cursor + 1);
            return Some(*hint);
        }
        let idx = hints.partition_point(|h| h.paren_start < start_u32);
        let mut i = idx;
        while let Some(hint) = hints.get(i) {
            if hint.paren_start != start_u32 {
                break;
            }
            if hint.context == context {
                cache.pass2_for_head_cursor.set(i + 1);
                return Some(*hint);
            }
            i += 1;
        }
        None
    }

    pub(in crate::engine::compiler) fn record_summary_for_head_hint(
        &self,
        paren_start: usize,
        context: LexContext,
        has_semicolon: bool,
        inner_start: Option<usize>,
        iteration_hint: Option<ForIterationKind>,
    ) {
        if !self.is_summary() {
            return;
        }
        let (Ok(paren_start), Ok(inner_start)) = (
            u32::try_from(paren_start),
            u32::try_from(inner_start.unwrap_or(0)),
        ) else {
            return;
        };
        let mut cache = self.lookahead.borrow_mut();
        if cache.summary_for_head_hints.len() < MAX_SUMMARY_FOR_HEAD_HINTS {
            cache.summary_for_head_hints.push((
                self.current_function,
                ForHeadHint {
                    paren_start,
                    context,
                    has_semicolon,
                    inner_start,
                    iteration_hint,
                },
            ));
        }
    }

    /// One memoized probe step: scan `goal` from the probe lexer's current
    /// position, reusing a memoized token when possible. A hit repositions the
    /// lexer at the token end, so the caller observes the same state a miss
    /// would leave behind.
    pub(in crate::engine::compiler) fn probe_token(
        &self,
        lexer: &mut Lexer<'source>,
        goal: LexicalGoal,
    ) -> Result<Token<'source>, LexError> {
        let context = lexer.context();
        let start = lexer.current_position().byte_offset;
        if let Some(token) = self.lookahead_peek(start, goal, context) {
            lexer.seek(token.span.end);
            return Ok(token);
        }
        let token = lexer.next_token_with_goal(goal)?;
        self.lookahead
            .borrow_mut()
            .insert(start, goal, context, token);
        Ok(token)
    }

    fn lookahead_peek(
        &self,
        start: usize,
        goal: LexicalGoal,
        context: LexContext,
    ) -> Option<Token<'source>> {
        self.lookahead.borrow().peek(start, goal, context).copied()
    }

    /// Drops memoized scans invalidated by a goal or context change.
    pub(in crate::engine::compiler) fn lookahead_invalidate_from(&mut self, start: usize) {
        self.lookahead.get_mut().invalidate_from(start);
    }

    /// Copy a memoized token directly into the committed parser slot. The
    /// committed cursor is monotone between explicit rewinds, so entries
    /// before it can be discarded and the first remaining entry usually hits.
    /// Rewinds safely miss and rescan when their old entries were discarded.
    #[inline]
    pub(in crate::engine::compiler) fn take_lookahead(
        &mut self,
        start: usize,
        goal: LexicalGoal,
        context: LexContext,
    ) -> bool {
        let cache = self.lookahead.get_mut();
        if cache.base == cache.entries.len() {
            return false;
        }
        cache.invalidate_before(start);
        let Some(entry) = cache.active().first() else {
            return false;
        };
        if entry.start != start {
            return false;
        }
        let token = if entry.goal == goal && entry.context == context {
            &entry.token
        } else if let Some(token) = cache.peek(start, goal, context) {
            token
        } else {
            return false;
        };
        self.lexer.seek(token.span.end);
        self.token = *token;
        true
    }

    #[cfg(test)]
    pub(in crate::engine::compiler) fn lookahead_entry_count(&self) -> usize {
        self.lookahead.borrow().len()
    }

    #[cfg(test)]
    pub(in crate::engine::compiler) fn lookahead_insert(
        &self,
        start: usize,
        goal: LexicalGoal,
        context: LexContext,
        token: Token<'source>,
    ) {
        self.lookahead
            .borrow_mut()
            .insert(start, goal, context, token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::compiler::lexer::Lexer;
    use crate::engine::compiler::lexer::LexicalGoal;

    #[test]
    fn cache_orders_entries_and_scopes_invalidation() {
        let mut lexer = Lexer::new("alpha beta gamma");
        let alpha = lexer.next_token().unwrap();
        let beta = lexer.next_token().unwrap();
        let gamma = lexer.next_token().unwrap();
        let context = LexContext::default();
        let mut cache = LookaheadCache::default();
        cache.insert(
            alpha.span.start.byte_offset,
            LexicalGoal::Div,
            context,
            alpha,
        );
        cache.insert(beta.span.start.byte_offset, LexicalGoal::Div, context, beta);
        cache.insert(
            gamma.span.start.byte_offset,
            LexicalGoal::Div,
            context,
            gamma,
        );

        assert_eq!(
            cache.peek(alpha.span.start.byte_offset, LexicalGoal::Div, context),
            Some(&alpha)
        );
        assert_eq!(
            cache.peek(beta.span.start.byte_offset, LexicalGoal::RegExp, context),
            None
        );

        cache.invalidate_from(beta.span.start.byte_offset);
        assert_eq!(
            cache.peek(alpha.span.start.byte_offset, LexicalGoal::Div, context),
            Some(&alpha)
        );
        assert_eq!(
            cache.peek(beta.span.start.byte_offset, LexicalGoal::Div, context),
            None
        );

        cache.insert(beta.span.start.byte_offset, LexicalGoal::Div, context, beta);
        cache.insert(
            gamma.span.start.byte_offset,
            LexicalGoal::Div,
            context,
            gamma,
        );
        cache.invalidate_before(beta.span.start.byte_offset);
        assert_eq!(cache.len(), 2);
        assert_eq!(
            cache.peek(alpha.span.start.byte_offset, LexicalGoal::Div, context),
            None
        );
        assert_eq!(
            cache.peek(beta.span.start.byte_offset, LexicalGoal::Div, context),
            Some(&beta)
        );
    }

    #[test]
    fn cache_inserts_keep_offsets_sorted() {
        let mut lexer = Lexer::new("alpha beta gamma");
        let alpha = lexer.next_token().unwrap();
        let beta = lexer.next_token().unwrap();
        let context = LexContext::default();
        let mut cache = LookaheadCache::default();
        cache.insert(beta.span.start.byte_offset, LexicalGoal::Div, context, beta);
        cache.insert(
            alpha.span.start.byte_offset,
            LexicalGoal::Div,
            context,
            alpha,
        );
        assert_eq!(cache.entries[0].start, alpha.span.start.byte_offset);
        assert_eq!(cache.entries[1].start, beta.span.start.byte_offset);
    }

    #[test]
    fn cache_bounds_entries_and_compacts_the_invalidated_prefix() {
        let mut lexer = Lexer::new("alpha beta gamma");
        let beta = lexer.next_token().unwrap();
        let context = LexContext::default();

        let mut cache = LookaheadCache::default();
        for offset in 0..MAX_ENTRIES + 10 {
            cache.insert(1_000_000 + offset, LexicalGoal::Div, context, beta);
        }
        assert_eq!(cache.len(), MAX_ENTRIES);

        let mut cache = LookaheadCache::default();
        for offset in 0..2 * COMPACT_MIN_PREFIX {
            cache.insert(offset, LexicalGoal::Div, context, beta);
        }
        cache.invalidate_before(COMPACT_MIN_PREFIX);
        assert_eq!(cache.base, 0);
        assert_eq!(cache.len(), COMPACT_MIN_PREFIX);
        assert_eq!(cache.peek(0, LexicalGoal::Div, context), None);
        assert_eq!(
            cache.peek(COMPACT_MIN_PREFIX, LexicalGoal::Div, context),
            Some(&beta)
        );
    }

    #[test]
    fn sequential_hint_checks_context_after_insert_and_compaction() {
        let mut lexer = Lexer::new("yield /x/");
        let identifier = lexer.next_token().unwrap();
        let context = LexContext::default();
        let strict = LexContext {
            strict: true,
            ..context
        };
        lexer.seek(identifier.span.start);
        lexer.set_context(strict);
        let keyword = lexer.next_token().unwrap();
        let mut cache = LookaheadCache::default();
        for offset in 0..256 {
            cache.insert(offset, LexicalGoal::Div, context, identifier);
        }
        for offset in 128..256 {
            assert_eq!(
                cache.peek(offset, LexicalGoal::Div, context),
                Some(&identifier)
            );
        }
        cache.insert(200, LexicalGoal::Div, strict, keyword);
        cache.invalidate_before(129);
        for offset in (129..256).rev() {
            assert_eq!(
                cache.peek(offset, LexicalGoal::Div, context),
                Some(&identifier)
            );
        }
        assert_eq!(cache.peek(200, LexicalGoal::Div, strict), Some(&keyword));
        assert_eq!(cache.peek(200, LexicalGoal::RegExp, strict), None);
        cache.invalidate_from(200);
        assert_eq!(cache.peek(200, LexicalGoal::Div, strict), None);
        assert_eq!(
            cache.peek(199, LexicalGoal::Div, context),
            Some(&identifier)
        );
    }
}
