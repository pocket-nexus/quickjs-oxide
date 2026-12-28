//! Conservative facts about consumed UTF-16 text, plus fast search plans.
//! Assertions and references deliberately lose information rather than making
//! assumptions about captures.

use super::{
    Atom, CharacterRange, Expression, ModifierState, RegExpFlags, Term, latin1_class_bitmap,
    space_ranges,
};
use crate::fast::{FastClassRepeat, build_class_repeat};
use crate::unicode::case::regexp_canonicalize;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

const MAX_LITERAL: usize = 256;

/// 256-bit Latin-1 membership plus a flag for any UTF-16 code unit >= 256.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FirstSet {
    pub(crate) latin1: [u64; 4],
    pub(crate) non_latin1: bool,
}

impl FirstSet {
    pub(crate) const fn empty() -> Self {
        Self {
            latin1: [0; 4],
            non_latin1: false,
        }
    }

    pub(crate) const fn any() -> Self {
        Self {
            latin1: [u64::MAX; 4],
            non_latin1: true,
        }
    }

    pub(crate) fn union(&mut self, other: &Self) {
        self.latin1[0] |= other.latin1[0];
        self.latin1[1] |= other.latin1[1];
        self.latin1[2] |= other.latin1[2];
        self.latin1[3] |= other.latin1[3];
        self.non_latin1 |= other.non_latin1;
    }

    pub(crate) fn is_disjoint_from(&self, other: &Self) -> bool {
        (self.latin1[0] & other.latin1[0]) == 0
            && (self.latin1[1] & other.latin1[1]) == 0
            && (self.latin1[2] & other.latin1[2]) == 0
            && (self.latin1[3] & other.latin1[3]) == 0
            && !(self.non_latin1 && other.non_latin1)
    }

    #[inline(always)]
    pub(crate) fn contains_byte(&self, byte: u8) -> bool {
        (self.latin1[(byte >> 6) as usize] >> (byte & 63)) & 1 != 0
    }

    #[inline(always)]
    pub(crate) fn contains(&self, unit: u16) -> bool {
        if unit < 256 {
            self.contains_byte(unit as u8)
        } else {
            self.non_latin1
        }
    }

    pub(crate) fn classify_latin1(&self) -> FirstFast {
        if self.latin1 == [u64::MAX; 4] {
            return FirstFast::Any;
        }
        let count = self.latin1[0].count_ones()
            + self.latin1[1].count_ones()
            + self.latin1[2].count_ones()
            + self.latin1[3].count_ones();
        if count == 0 {
            return FirstFast::None;
        }
        if count == 1 {
            return FirstFast::SingleByte(self.nth_byte(0));
        }
        if count == 2 {
            return FirstFast::TwoBytes(self.nth_byte(0), self.nth_byte(1));
        }
        if count == 3 {
            return FirstFast::ThreeBytes(self.nth_byte(0), self.nth_byte(1), self.nth_byte(2));
        }
        let lo = self.nth_byte(0);
        let hi = self.last_byte();
        if u32::from(hi) - u32::from(lo) + 1 == count {
            return FirstFast::Range(lo, hi);
        }
        FirstFast::Bitmap
    }

    fn last_byte(&self) -> u8 {
        for word_idx in (0..4).rev() {
            let word = self.latin1[word_idx];
            if word != 0 {
                let bit = 63 - word.leading_zeros();
                return ((word_idx as u32) * 64 + bit) as u8;
            }
        }
        0
    }

    fn nth_byte(&self, mut n: u32) -> u8 {
        for (word_idx, &word) in self.latin1.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let tz = w.trailing_zeros();
                if n == 0 {
                    return ((word_idx as u32) * 64 + tz) as u8;
                }
                n -= 1;
                w &= w - 1;
            }
        }
        0
    }

    pub(crate) fn literal(value: u32, ignore_case: bool, unicode: bool) -> Self {
        if ignore_case {
            let canonical = regexp_canonicalize(value, unicode);
            return Self::ranges(
                &[CharacterRange::new(canonical, canonical)],
                false,
                true,
                unicode,
            );
        }
        let mut set = Self::empty();
        if value < 256 {
            set.latin1[(value >> 6) as usize] = 1u64 << (value & 63);
        } else {
            set.non_latin1 = true;
        }
        set
    }

    pub(crate) fn ranges(
        ranges: &[CharacterRange],
        inverted: bool,
        ignore_case: bool,
        unicode: bool,
    ) -> Self {
        let latin1 = latin1_class_bitmap(ranges, inverted, ignore_case, unicode);
        // Case folding can bring non-Latin-1 input (U+212A, U+017F, U+0178,
        // U+039C, U+03BC) into Latin-1 ranges; keep non_latin1 conservative.
        let non_latin1 = inverted || ignore_case || ranges.iter().any(|range| range.end >= 256);
        Self { latin1, non_latin1 }
    }

    pub(crate) fn dot(dot_all: bool) -> Self {
        if dot_all {
            return Self::any();
        }
        let mut set = Self::any();
        set.latin1[0] &= !((1u64 << 0x0a) | (1u64 << 0x0d));
        set
    }

    pub(crate) fn space(inverted: bool) -> Self {
        let mut set = Self::empty();
        // Latin-1 whitespace: 0x09..=0x0d, 0x20, 0xa0.
        set.latin1[0] = (0x1fu64 << 9) | (1u64 << 0x20);
        set.latin1[2] = 1u64 << (0xa0 - 128);
        set.non_latin1 = true;
        if inverted {
            for word in &mut set.latin1 {
                *word = !*word;
            }
        }
        set
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FirstFast {
    Any,
    None,
    SingleByte(u8),
    TwoBytes(u8, u8),
    ThreeBytes(u8, u8, u8),
    Range(u8, u8),
    Bitmap,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RequiredLiteral {
    pub(crate) units: Box<[u16]>,
    pub(crate) bytes: Option<Box<[u8]>>,
    pub(crate) ignore_case_ascii: bool,
    pub(crate) has_ks_unicode: bool,
    pub(crate) min_prefix: usize,
    pub(crate) max_prefix: Option<usize>,
}

impl RequiredLiteral {
    fn owned_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.units)
            + self
                .bytes
                .as_ref()
                .map_or(0, |b| core::mem::size_of_val(&**b))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExactLiteral {
    pub(crate) units: Box<[u16]>,
    pub(crate) bytes: Option<Box<[u8]>>,
    pub(crate) ignore_case_ascii: bool,
    pub(crate) has_ks_unicode: bool,
    pub(crate) word_start: bool,
    pub(crate) word_end: bool,
}

impl ExactLiteral {
    fn owned_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.units)
            + self
                .bytes
                .as_ref()
                .map_or(0, |b| core::mem::size_of_val(&**b))
    }
}

/// Capture-free specialized search plans that bypass the general VM loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FastPlan {
    None,
    /// Pure exact literal (case-sensitive or case-insensitive ASCII).
    Literal(ExactLiteral),
    /// Unanchored capture-free single greedy class repeat with minimum >= 1
    /// (e.g. `\s+`, `\d+`, `[a-z]+`, `[^\s]+`).
    SingleClassRepeat(Box<FastClassRepeat>),
    /// Non-multiline capture-free `^C1 | C2$` or `C2$` where `C1` and `C2` are
    /// greedy class repeats (e.g. `/^\s+|\s+$/g`, `/^\s*|\s*$/g`, `/^[\s\xa0]+|[\s\xa0]+$/g`).
    StartOrEndClass {
        start_prefix: Option<Box<FastClassRepeat>>,
        end_suffix: Box<FastClassRepeat>,
    },
}

impl FastPlan {
    fn owned_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Literal(lit) => lit.owned_bytes(),
            Self::SingleClassRepeat(rep) => size_of::<FastClassRepeat>() + rep.owned_bytes(),
            Self::StartOrEndClass {
                start_prefix,
                end_suffix,
            } => {
                start_prefix
                    .as_ref()
                    .map_or(0, |r| size_of::<FastClassRepeat>() + r.owned_bytes())
                    + size_of::<FastClassRepeat>()
                    + end_suffix.owned_bytes()
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SearchPlan {
    pub(crate) anchored: bool,
    /// When every alternative is non-multiline end-anchored (`$`) and has a
    /// finite maximum UTF-16 length, the candidate start can jump to
    /// `input.len().saturating_sub(max_len)`.
    pub(crate) end_anchored_max_len: Option<usize>,
    pub(crate) minimum: usize,
    pub(crate) first: FirstSet,
    pub(crate) first_fast: FirstFast,
    pub(crate) required: Option<RequiredLiteral>,
    pub(crate) fast_plan: FastPlan,
    /// When true, `fast_plan` is valid only in `SPAN_ONLY` mode (pattern has
    /// capturing groups whose values are ignored by `find_*`).
    pub(crate) fast_plan_span_only: bool,
}

impl Default for SearchPlan {
    fn default() -> Self {
        Self {
            anchored: false,
            end_anchored_max_len: None,
            minimum: 0,
            first: FirstSet::any(),
            first_fast: FirstFast::Any,
            required: None,
            fast_plan: FastPlan::None,
            fast_plan_span_only: false,
        }
    }
}

impl SearchPlan {
    pub(super) fn owned_bytes(&self) -> usize {
        self.required
            .as_ref()
            .map_or(0, RequiredLiteral::owned_bytes)
            + self.fast_plan.owned_bytes()
    }

    pub(super) fn analyze(expression: &Expression, flags: RegExpFlags, no_captures: bool) -> Self {
        let modifiers = ModifierState::from_flags(flags);
        let unicode = flags.is_unicode();
        let facts = expression_facts(expression, modifiers, unicode);
        let mut fast_plan = FastPlan::None;
        let mut fast_plan_span_only = false;

        if let Some(exact) = facts.exact_run.as_ref().map(LiteralRun::to_exact) {
            fast_plan = FastPlan::Literal(exact);
            fast_plan_span_only = !no_captures;
        } else if let Some(exact) = try_word_bounded_literal(expression, modifiers, unicode) {
            fast_plan = FastPlan::Literal(exact);
            fast_plan_span_only = !no_captures;
        } else if let Some(plan) = try_single_class_repeat(expression, modifiers, unicode) {
            fast_plan = plan;
            fast_plan_span_only = !no_captures;
        } else if let Some(plan) = try_start_or_end_class(expression, modifiers, unicode) {
            fast_plan = plan;
            fast_plan_span_only = !no_captures;
        }

        let first = if facts.minimum == 0 {
            FirstSet::any()
        } else {
            facts.first
        };
        let first_fast = first.classify_latin1();
        let required = if matches!(fast_plan, FastPlan::None) || fast_plan_span_only {
            facts.required
        } else {
            None
        };
        let end_anchored_max_len = if facts.end_anchored {
            facts.maximum
        } else {
            None
        };
        Self {
            anchored: facts.anchored,
            end_anchored_max_len,
            minimum: facts.minimum,
            first,
            first_fast,
            required,
            fast_plan,
            fast_plan_span_only,
        }
    }
}

fn unwrap_trivial_group(term: &Term, modifiers: ModifierState) -> Option<(&Term, ModifierState)> {
    if term.quantifier.is_some() {
        return Some((term, modifiers));
    }
    if let Atom::Group {
        capture: None,
        modifiers: local,
        expression,
    } = &term.atom
        && expression.alternatives.len() == 1
        && expression.alternatives[0].len() == 1
    {
        return unwrap_trivial_group(&expression.alternatives[0][0], local.unwrap_or(modifiers));
    }
    Some((term, modifiers))
}

fn extract_greedy_class_repeat(
    term: &Term,
    modifiers: ModifierState,
    unicode: bool,
) -> Option<FastClassRepeat> {
    let (term, modifiers) = unwrap_trivial_group(term, modifiers)?;
    let q = term.quantifier?;
    if !q.greedy || q.maximum == Some(0) {
        return None;
    }
    build_class_repeat(&term.atom, q, modifiers, unicode, true)
}

fn try_word_bounded_literal(
    expression: &Expression,
    modifiers: ModifierState,
    unicode: bool,
) -> Option<ExactLiteral> {
    if expression.alternatives.len() != 1 {
        return None;
    }
    let mut slice = expression.alternatives[0].as_slice();
    let mut word_start = false;
    let mut word_end = false;
    while let Some(first) = slice.first() {
        if first.quantifier.is_none()
            && matches!(first.atom, Atom::WordBoundary { inverted: false })
        {
            word_start = true;
            slice = &slice[1..];
        } else {
            break;
        }
    }
    while let Some(last) = slice.last() {
        if last.quantifier.is_none() && matches!(last.atom, Atom::WordBoundary { inverted: false })
        {
            word_end = true;
            slice = &slice[..slice.len() - 1];
        } else {
            break;
        }
    }
    if (!word_start && !word_end) || slice.is_empty() {
        return None;
    }
    let mut run = LiteralRun::empty();
    for term in slice {
        let tf = term_facts(term, modifiers, unicode);
        let exact = tf.exact_run?;
        if !run.merge(&exact) {
            return None;
        }
    }
    if run.is_empty() {
        return None;
    }
    let mut exact = run.to_exact();
    exact.word_start = word_start;
    exact.word_end = word_end;
    Some(exact)
}

fn try_single_class_repeat(
    expression: &Expression,
    modifiers: ModifierState,
    unicode: bool,
) -> Option<FastPlan> {
    if expression.alternatives.len() != 1 || expression.alternatives[0].len() != 1 {
        return None;
    }
    let rep = extract_greedy_class_repeat(&expression.alternatives[0][0], modifiers, unicode)?;
    if rep.minimum == 0 {
        return None;
    }
    Some(FastPlan::SingleClassRepeat(Box::new(rep)))
}

fn is_start_class_seq(
    seq: &[Term],
    modifiers: ModifierState,
    unicode: bool,
) -> Option<FastClassRepeat> {
    if modifiers.multiline || seq.len() != 2 {
        return None;
    }
    if !matches!(seq[0].atom, Atom::LineStart) || seq[0].quantifier.is_some() {
        return None;
    }
    extract_greedy_class_repeat(&seq[1], modifiers, unicode)
}

fn is_end_class_seq(
    seq: &[Term],
    modifiers: ModifierState,
    unicode: bool,
) -> Option<FastClassRepeat> {
    if modifiers.multiline || seq.len() != 2 {
        return None;
    }
    if !matches!(seq[1].atom, Atom::LineEnd) || seq[1].quantifier.is_some() {
        return None;
    }
    extract_greedy_class_repeat(&seq[0], modifiers, unicode)
}

fn try_start_or_end_class(
    expression: &Expression,
    modifiers: ModifierState,
    unicode: bool,
) -> Option<FastPlan> {
    if modifiers.multiline {
        return None;
    }
    match expression.alternatives.as_slice() {
        [only] => {
            let end_suffix = is_end_class_seq(only, modifiers, unicode)?;
            Some(FastPlan::StartOrEndClass {
                start_prefix: None,
                end_suffix: Box::new(end_suffix),
            })
        }
        [first, second] => {
            let start_prefix = is_start_class_seq(first, modifiers, unicode)?;
            let end_suffix = is_end_class_seq(second, modifiers, unicode)?;
            Some(FastPlan::StartOrEndClass {
                start_prefix: Some(Box::new(start_prefix)),
                end_suffix: Box::new(end_suffix),
            })
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LiteralRun {
    units: Vec<u16>,
    ignore_case_ascii: bool,
    has_ks_unicode: bool,
}

impl LiteralRun {
    fn empty() -> Self {
        Self {
            units: Vec::new(),
            ignore_case_ascii: false,
            has_ks_unicode: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    fn can_merge(&self, other: &Self) -> bool {
        if self.units.len().saturating_add(other.units.len()) > MAX_LITERAL {
            return false;
        }
        if self.is_empty() || other.is_empty() {
            return true;
        }
        if self.ignore_case_ascii == other.ignore_case_ascii {
            return true;
        }
        // Allow merging a case-sensitive ASCII run with a case-insensitive ASCII run
        // ONLY if the case-sensitive part has no ASCII letters (e.g. `=` or `-` or digits).
        if !self.ignore_case_ascii {
            self.units
                .iter()
                .all(|&u| u < 128 && !(u as u8).is_ascii_alphabetic())
        } else {
            other
                .units
                .iter()
                .all(|&u| u < 128 && !(u as u8).is_ascii_alphabetic())
        }
    }

    fn merge(&mut self, other: &Self) -> bool {
        if !self.can_merge(other) {
            return false;
        }
        if other.is_empty() {
            return true;
        }
        if self.is_empty() {
            self.ignore_case_ascii = other.ignore_case_ascii;
            self.has_ks_unicode = other.has_ks_unicode;
        } else {
            self.ignore_case_ascii |= other.ignore_case_ascii;
            self.has_ks_unicode |= other.has_ks_unicode;
        }
        self.units.extend_from_slice(&other.units);
        true
    }

    fn to_exact(&self) -> ExactLiteral {
        let bytes = if self.units.iter().all(|&u| u <= 0xFF) {
            Some(
                self.units
                    .iter()
                    .map(|&u| u as u8)
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            )
        } else {
            None
        };
        ExactLiteral {
            units: self.units.clone().into_boxed_slice(),
            bytes,
            ignore_case_ascii: self.ignore_case_ascii,
            has_ks_unicode: self.has_ks_unicode,
            word_start: false,
            word_end: false,
        }
    }

    fn to_required(&self, min_prefix: usize, max_prefix: Option<usize>) -> RequiredLiteral {
        let exact = self.to_exact();
        RequiredLiteral {
            units: exact.units,
            bytes: exact.bytes,
            ignore_case_ascii: exact.ignore_case_ascii,
            has_ks_unicode: exact.has_ks_unicode,
            min_prefix,
            max_prefix,
        }
    }
}

pub(crate) struct Facts {
    pub(crate) minimum: usize,
    pub(crate) maximum: Option<usize>,
    pub(crate) first: FirstSet,
    required: Option<RequiredLiteral>,
    exact_run: Option<LiteralRun>,
    anchored: bool,
    end_anchored: bool,
}

impl Facts {
    fn empty() -> Self {
        Self {
            minimum: 0,
            maximum: Some(0),
            first: FirstSet::empty(),
            required: None,
            exact_run: Some(LiteralRun::empty()),
            anchored: false,
            end_anchored: false,
        }
    }

    fn choose_required(&mut self, required: RequiredLiteral) {
        if required.units.is_empty() {
            return;
        }
        // Prefer longer required literals; on ties prefer case-sensitive or bounded prefix.
        let better = match &self.required {
            None => true,
            Some(old) => {
                required.units.len() > old.units.len()
                    || (required.units.len() == old.units.len()
                        && ((!required.ignore_case_ascii && old.ignore_case_ascii)
                            || (required.max_prefix.is_some() && old.max_prefix.is_none())))
            }
        };
        if better {
            self.required = Some(required);
        }
    }
}

fn add(left: Option<usize>, right: Option<usize>) -> Option<usize> {
    left?.checked_add(right?)
}

pub(crate) fn expression_facts(
    expression: &Expression,
    modifiers: ModifierState,
    unicode: bool,
) -> Facts {
    let mut alternatives = expression.alternatives.iter().map(|sequence| {
        let mut result = Facts::empty();
        let mut run = LiteralRun::empty();
        let mut run_min_prefix = 0usize;
        let mut run_max_prefix = Some(0usize);
        for term in sequence {
            let facts = term_facts(term, modifiers, unicode);
            if result.minimum == 0 {
                result.first.union(&facts.first);
            }
            if result.maximum == Some(0) {
                result.anchored |= facts.anchored;
            }
            if facts.maximum == Some(0) {
                result.end_anchored |= facts.end_anchored;
            } else {
                result.end_anchored = facts.end_anchored;
            }
            if let Some(required) = facts.required {
                result.choose_required(RequiredLiteral {
                    units: required.units,
                    bytes: required.bytes,
                    ignore_case_ascii: required.ignore_case_ascii,
                    has_ks_unicode: required.has_ks_unicode,
                    min_prefix: result.minimum.saturating_add(required.min_prefix),
                    max_prefix: add(result.maximum, required.max_prefix),
                });
            }
            if let Some(exact_run) = &facts.exact_run {
                if !exact_run.is_empty() {
                    if run.is_empty() {
                        run_min_prefix = result.minimum;
                        run_max_prefix = result.maximum;
                    }
                    if !run.merge(exact_run) {
                        result.choose_required(run.to_required(run_min_prefix, run_max_prefix));
                        run = exact_run.clone();
                        run_min_prefix = result.minimum;
                        run_max_prefix = result.maximum;
                    }
                }
            } else if !run.is_empty() {
                result.choose_required(run.to_required(run_min_prefix, run_max_prefix));
                run = LiteralRun::empty();
            }
            result.exact_run = match (result.exact_run.take(), facts.exact_run) {
                (Some(mut left), Some(right)) => left.merge(&right).then_some(left),
                _ => None,
            };
            result.minimum = result.minimum.saturating_add(facts.minimum);
            result.maximum = add(result.maximum, facts.maximum);
        }
        if !run.is_empty() {
            result.choose_required(run.to_required(run_min_prefix, run_max_prefix));
        }
        result
    });
    let mut result = alternatives.next().unwrap_or_else(Facts::empty);
    for other in alternatives {
        result.minimum = result.minimum.min(other.minimum);
        result.maximum = result
            .maximum
            .zip(other.maximum)
            .map(|(left, right)| left.max(right));
        result.first.union(&other.first);
        result.anchored &= other.anchored;
        result.end_anchored &= other.end_anchored;
        if result.exact_run != other.exact_run {
            result.exact_run = None;
        }
        result.required = match (result.required.take(), other.required) {
            (Some(left), Some(right))
                if left.units == right.units
                    && left.ignore_case_ascii == right.ignore_case_ascii =>
            {
                Some(RequiredLiteral {
                    units: left.units,
                    bytes: left.bytes,
                    ignore_case_ascii: left.ignore_case_ascii,
                    has_ks_unicode: left.has_ks_unicode || right.has_ks_unicode,
                    min_prefix: left.min_prefix.min(right.min_prefix),
                    max_prefix: left
                        .max_prefix
                        .zip(right.max_prefix)
                        .map(|(left, right)| left.max(right)),
                })
            }
            _ => None,
        };
    }
    result
}

pub(crate) fn term_facts(term: &Term, modifiers: ModifierState, unicode: bool) -> Facts {
    let mut result = atom_facts(&term.atom, modifiers, unicode);
    let Some(quantifier) = term.quantifier else {
        return result;
    };
    if quantifier.maximum == Some(0) {
        return Facts::empty();
    }
    result.minimum = result.minimum.saturating_mul(quantifier.minimum as usize);
    result.maximum = if result.maximum == Some(0) {
        Some(0)
    } else {
        result
            .maximum
            .zip(quantifier.maximum)
            .and_then(|(size, count)| size.checked_mul(count as usize))
    };
    let old_exact = result.exact_run.take();
    if quantifier.minimum > 0 {
        result.exact_run = old_exact.and_then(|run| {
            let count = quantifier.minimum as usize;
            if quantifier.maximum != Some(quantifier.minimum)
                || run.units.len().saturating_mul(count) > MAX_LITERAL
            {
                if !run.is_empty() {
                    result.choose_required(run.to_required(0, Some(0)));
                }
                return None;
            }
            if run.units.is_empty() {
                Some(run)
            } else {
                Some(LiteralRun {
                    units: run.units.repeat(count),
                    ignore_case_ascii: run.ignore_case_ascii,
                    has_ks_unicode: run.has_ks_unicode,
                })
            }
        });
    } else {
        result.required = None;
        result.anchored = false;
        result.end_anchored = false;
    }
    result
}

fn atom_facts(atom: &Atom, modifiers: ModifierState, unicode: bool) -> Facts {
    let mut result = Facts::empty();
    match atom {
        Atom::Literal(value) => {
            result.first = FirstSet::literal(*value, modifiers.ignore_case, unicode);
            let units = if *value > 0xffff {
                vec![
                    ((*value - 0x10000) / 1024 + 0xd800) as u16,
                    ((*value - 0x10000) % 1024 + 0xdc00) as u16,
                ]
            } else {
                vec![*value as u16]
            };
            result.minimum = units.len();
            result.maximum = Some(units.len());
            let lone_surrogate = unicode && (0xd800..=0xdfff).contains(value);
            if lone_surrogate {
                result.exact_run = None;
            } else if !modifiers.ignore_case {
                result.exact_run = Some(LiteralRun {
                    units,
                    ignore_case_ascii: false,
                    has_ks_unicode: false,
                });
            } else if *value < 128 {
                let b = *value as u8;
                let lower = b.to_ascii_lowercase();
                let is_letter = b.is_ascii_alphabetic();
                let has_ks_unicode = unicode && matches!(lower, b'k' | b's');
                result.exact_run = Some(LiteralRun {
                    units: vec![u16::from(lower)],
                    ignore_case_ascii: is_letter,
                    has_ks_unicode,
                });
            } else {
                result.exact_run = None;
            }
        }
        Atom::Group {
            modifiers: local,
            expression,
            ..
        } => return expression_facts(expression, local.unwrap_or(modifiers), unicode),
        Atom::LineStart => {
            result.anchored = !modifiers.multiline;
            result.exact_run = None;
        }
        Atom::LineEnd => {
            result.end_anchored = !modifiers.multiline;
            result.exact_run = None;
        }
        Atom::WordBoundary { .. } | Atom::LookAround { .. } => {
            result.exact_run = None;
        }
        Atom::BackReference { .. } => {
            result.first = FirstSet::any();
            result.maximum = None;
            result.exact_run = None;
        }
        Atom::Class(class) => {
            result.minimum = 1;
            result.maximum = Some(if unicode { 2 } else { 1 });
            result.exact_run = None;
            result.first = FirstSet::ranges(
                &class.ranges,
                class.inverted,
                modifiers.ignore_case,
                unicode,
            );
            for string in &class.strings {
                let length = string
                    .iter()
                    .map(|value| if *value > 0xffff { 2 } else { 1 })
                    .sum();
                result.minimum = result.minimum.min(length);
                result.maximum = result.maximum.map(|maximum| maximum.max(length));
                if let Some(value) = string.first() {
                    result
                        .first
                        .union(&FirstSet::literal(*value, modifiers.ignore_case, unicode));
                }
            }
        }
        Atom::Dot => {
            result.minimum = 1;
            result.maximum = Some(if unicode { 2 } else { 1 });
            result.first = FirstSet::dot(modifiers.dot_all);
            result.exact_run = None;
        }
        Atom::Space { inverted } => {
            result.minimum = 1;
            result.maximum = Some(if unicode { 2 } else { 1 });
            result.first = FirstSet::space(*inverted);
            result.exact_run = None;
        }
    }
    let _ = space_ranges;
    result
}

/// Allocation-free `(minimum_utf16_len, FirstSet)` query for `FastBuilder`
/// guards, follow sets, and alternation dispatch.
pub(crate) fn sequence_first_min(
    sequence: &[Term],
    modifiers: ModifierState,
    unicode: bool,
) -> (usize, FirstSet) {
    let mut min_len = 0usize;
    let mut first = FirstSet::empty();
    for term in sequence {
        let (t_min, t_first) = term_first_min(term, modifiers, unicode);
        if min_len == 0 {
            first.union(&t_first);
        }
        min_len = min_len.saturating_add(t_min);
    }
    (min_len, first)
}

pub(crate) fn term_first_min(
    term: &Term,
    modifiers: ModifierState,
    unicode: bool,
) -> (usize, FirstSet) {
    let Some(q) = term.quantifier else {
        return atom_first_min(&term.atom, modifiers, unicode);
    };
    if q.maximum == Some(0) {
        return (0, FirstSet::empty());
    }
    let (a_min, a_first) = atom_first_min(&term.atom, modifiers, unicode);
    (a_min.saturating_mul(q.minimum as usize), a_first)
}

pub(crate) fn atom_first_min(
    atom: &Atom,
    modifiers: ModifierState,
    unicode: bool,
) -> (usize, FirstSet) {
    match atom {
        Atom::Literal(value) => (
            if *value > 0xffff { 2 } else { 1 },
            FirstSet::literal(*value, modifiers.ignore_case, unicode),
        ),
        Atom::Group {
            modifiers: local,
            expression,
            ..
        } => {
            let m = local.unwrap_or(modifiers);
            let mut alts = expression
                .alternatives
                .iter()
                .map(|seq| sequence_first_min(seq, m, unicode));
            let Some((mut min_len, mut first)) = alts.next() else {
                return (0, FirstSet::empty());
            };
            for (o_min, o_first) in alts {
                min_len = min_len.min(o_min);
                first.union(&o_first);
            }
            (min_len, first)
        }
        Atom::LineStart | Atom::LineEnd | Atom::WordBoundary { .. } | Atom::LookAround { .. } => {
            (0, FirstSet::empty())
        }
        Atom::BackReference { .. } => (0, FirstSet::any()),
        Atom::Class(class) => {
            let mut min_len = 1usize;
            let mut first = FirstSet::ranges(
                &class.ranges,
                class.inverted,
                modifiers.ignore_case,
                unicode,
            );
            for string in &class.strings {
                let len = string.iter().map(|v| if *v > 0xffff { 2 } else { 1 }).sum();
                min_len = min_len.min(len);
                if let Some(value) = string.first() {
                    first.union(&FirstSet::literal(*value, modifiers.ignore_case, unicode));
                }
            }
            (min_len, first)
        }
        Atom::Dot => (1, FirstSet::dot(modifiers.dot_all)),
        Atom::Space { inverted } => (1, FirstSet::space(*inverted)),
    }
}
