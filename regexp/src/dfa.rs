//! Compact Latin-1 Anchored LeftmostFirst byte-class DFA.
//!
//! For any Latin-1-eligible pattern without backreferences, lookarounds, or
//! internal assertions, compiles a small priority-ordered DFA (`<= 96` states,
//! `<= 2048` transition entries / 4 KiB) preserving exact ECMAScript
//! leftmost-first match-end semantics via ordered NFA state lists with
//! post-`Match` pruning.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use crate::compiler::search::SearchPlan;
use crate::compiler::{
    Atom, Expression, ModifierState, Sequence, Term, latin1_class_bitmap, space_ranges,
};
use crate::executor::{ExecutionStop, Poller};
use crate::fast_exec::{find_required_latin1, skip_first_latin1};
use crate::flags::RegExpFlags;
use crate::unicode::case::regexp_canonicalize;

const MAX_NFA_NODES: usize = 192;
const MAX_BYTE_CLASSES: usize = 64;
const MAX_DFA_STATES: usize = 96;
const MAX_TRANSITIONS: usize = 2048;
const MAX_UNROLL: u32 = 16;

type FastPoller<'a> = Poller<'a, dyn FnMut() -> Result<u32, ExecutionStop> + 'a>;

#[derive(Clone, Copy, Debug)]
enum NfaNode {
    Match,
    ByteClass { mask: [u64; 4], next: u16 },
    Split { first: u16, second: u16 },
    LineStart { next: u16 },
    LineEnd { next: u16 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Latin1Dfa {
    byte_classes: [u8; 256],
    transitions: Box<[u16]>,
    stride: u16,
    start_zero: u16,
    start_nonzero: u16,
    match_start: u16,
    terminal_start: u16,
    /// Bit `s` is set iff state `s` can match at end-of-input (via `$` or
    /// unconditionally). `MAX_DFA_STATES <= 96 < 128`.
    eof_match_mask: u128,
    anchored_start: bool,
    anchored_end: bool,
}

#[inline(always)]
fn mask_contains(mask: &[u64; 4], byte: u8) -> bool {
    (mask[(byte >> 6) as usize] >> (byte & 63)) & 1 != 0
}

fn literal_latin1_mask(cp: u32, ignore_case: bool, unicode: bool) -> [u64; 4] {
    let mut mask = [0u64; 4];
    if !ignore_case {
        if cp < 256 {
            mask[(cp >> 6) as usize] |= 1u64 << (cp & 63);
        }
        return mask;
    }
    let target = regexp_canonicalize(cp, unicode);
    for b in 0u32..256u32 {
        if regexp_canonicalize(b, unicode) == target {
            mask[(b >> 6) as usize] |= 1u64 << (b & 63);
        }
    }
    mask
}

fn dot_latin1_mask(dot_all: bool) -> [u64; 4] {
    if dot_all {
        [u64::MAX; 4]
    } else {
        [
            u64::MAX ^ ((1u64 << b'\n') | (1u64 << b'\r')),
            u64::MAX,
            u64::MAX,
            u64::MAX,
        ]
    }
}

fn atom_can_match_empty(atom: &Atom) -> bool {
    match atom {
        Atom::Literal(_) | Atom::Dot | Atom::Space { .. } | Atom::Class(_) => false,
        Atom::Group { expression, .. } => expr_can_match_empty(expression),
        _ => true,
    }
}

fn seq_can_match_empty(seq: &Sequence) -> bool {
    seq.iter()
        .all(|t| t.quantifier.is_some_and(|q| q.minimum == 0) || atom_can_match_empty(&t.atom))
}

fn expr_can_match_empty(expr: &Expression) -> bool {
    expr.alternatives.iter().any(seq_can_match_empty)
}

struct NfaBuilder {
    nodes: Vec<NfaNode>,
    unicode: bool,
    failed: bool,
}

impl NfaBuilder {
    fn new(unicode: bool) -> Self {
        Self {
            nodes: Vec::new(),
            unicode,
            failed: false,
        }
    }

    fn push(&mut self, node: NfaNode) -> u16 {
        if self.nodes.len() >= MAX_NFA_NODES {
            self.failed = true;
            return 0;
        }
        let id = self.nodes.len() as u16;
        self.nodes.push(node);
        id
    }

    fn compile_expr(&mut self, expr: &Expression, mods: ModifierState, next: u16) -> u16 {
        if self.failed {
            return next;
        }
        let mut entry = None;
        for seq in expr.alternatives.iter().rev() {
            let branch = self.compile_seq(seq, mods, next);
            if self.failed {
                return next;
            }
            entry = Some(match entry {
                None => branch,
                Some(rest) => self.push(NfaNode::Split {
                    first: branch,
                    second: rest,
                }),
            });
        }
        entry.unwrap_or(next)
    }

    fn compile_seq(&mut self, seq: &[Term], mods: ModifierState, mut next: u16) -> u16 {
        for term in seq.iter().rev() {
            next = self.compile_term(term, mods, next);
            if self.failed {
                return next;
            }
        }
        next
    }

    fn compile_term(&mut self, term: &Term, mods: ModifierState, next: u16) -> u16 {
        match term.quantifier {
            None => self.compile_atom(&term.atom, mods, next),
            Some(q) => {
                if q.maximum == Some(0) {
                    return next;
                }
                if q.minimum > MAX_UNROLL {
                    self.failed = true;
                    return next;
                }
                let mut cur = match q.maximum {
                    Some(max) if max == q.minimum => next,
                    Some(max) => {
                        let extra = max - q.minimum;
                        if extra > MAX_UNROLL {
                            self.failed = true;
                            return next;
                        }
                        let mut tail = next;
                        for _ in 0..extra {
                            let body = self.compile_atom(&term.atom, mods, tail);
                            if self.failed {
                                return next;
                            }
                            tail = if q.greedy {
                                self.push(NfaNode::Split {
                                    first: body,
                                    second: next,
                                })
                            } else {
                                self.push(NfaNode::Split {
                                    first: next,
                                    second: body,
                                })
                            };
                        }
                        tail
                    }
                    None => {
                        // Require strictly non-empty loop body so no ECMAScript
                        // empty-iteration guard is needed.
                        if atom_can_match_empty(&term.atom) {
                            self.failed = true;
                            return next;
                        }
                        let split = self.push(NfaNode::Split {
                            first: next,
                            second: next,
                        });
                        if self.failed {
                            return next;
                        }
                        let body = self.compile_atom(&term.atom, mods, split);
                        if self.failed {
                            return next;
                        }
                        self.nodes[split as usize] = if q.greedy {
                            NfaNode::Split {
                                first: body,
                                second: next,
                            }
                        } else {
                            NfaNode::Split {
                                first: next,
                                second: body,
                            }
                        };
                        split
                    }
                };
                for _ in 0..q.minimum {
                    cur = self.compile_atom(&term.atom, mods, cur);
                    if self.failed {
                        return next;
                    }
                }
                cur
            }
        }
    }

    fn compile_atom(&mut self, atom: &Atom, mods: ModifierState, next: u16) -> u16 {
        match atom {
            Atom::Literal(cp) => {
                if self.unicode && mods.ignore_case {
                    self.failed = true;
                    return next;
                }
                let mask = literal_latin1_mask(*cp, mods.ignore_case, self.unicode);
                self.push(NfaNode::ByteClass { mask, next })
            }
            Atom::Dot => {
                let mask = dot_latin1_mask(mods.dot_all);
                self.push(NfaNode::ByteClass { mask, next })
            }
            Atom::Space { inverted } => {
                let mask = latin1_class_bitmap(&space_ranges(), *inverted, false, false);
                self.push(NfaNode::ByteClass { mask, next })
            }
            Atom::Class(class) => {
                if !class.strings.is_empty() || (self.unicode && mods.ignore_case) {
                    self.failed = true;
                    return next;
                }
                let mask =
                    latin1_class_bitmap(&class.ranges, class.inverted, mods.ignore_case, false);
                self.push(NfaNode::ByteClass { mask, next })
            }
            Atom::Group {
                modifiers,
                expression,
                ..
            } => {
                let inner_mods = modifiers.unwrap_or(mods);
                if self.unicode && inner_mods.ignore_case {
                    self.failed = true;
                    return next;
                }
                self.compile_expr(expression, inner_mods, next)
            }
            Atom::LineStart => {
                if mods.multiline {
                    self.failed = true;
                    return next;
                }
                self.push(NfaNode::LineStart { next })
            }
            Atom::LineEnd => {
                if mods.multiline {
                    self.failed = true;
                    return next;
                }
                self.push(NfaNode::LineEnd { next })
            }
            Atom::WordBoundary { .. } | Atom::BackReference { .. } | Atom::LookAround { .. } => {
                self.failed = true;
                next
            }
        }
    }
}

fn compute_byte_classes(nodes: &[NfaNode]) -> Option<([u8; 256], Vec<u8>)> {
    let mut masks: Vec<[u64; 4]> = Vec::new();
    for node in nodes {
        if let NfaNode::ByteClass { mask, .. } = *node
            && !masks.contains(&mask)
        {
            masks.push(mask);
        }
    }
    let mut classes = [0u8; 256];
    let mut num_classes = 1usize;
    for mask in &masks {
        let mut remap = [u8::MAX; MAX_BYTE_CLASSES];
        let mut has_zero = [false; MAX_BYTE_CLASSES];
        let mut has_one = [false; MAX_BYTE_CLASSES];
        for (b, &cls) in classes.iter().enumerate() {
            let c = cls as usize;
            if mask_contains(mask, b as u8) {
                has_one[c] = true;
            } else {
                has_zero[c] = true;
            }
        }
        let prev_classes = num_classes;
        for c in 0..prev_classes {
            if has_zero[c] && has_one[c] {
                if num_classes >= MAX_BYTE_CLASSES {
                    return None;
                }
                remap[c] = num_classes as u8;
                num_classes += 1;
            }
        }
        for (b, cls) in classes.iter_mut().enumerate() {
            let c = *cls as usize;
            if remap[c] != u8::MAX && mask_contains(mask, b as u8) {
                *cls = remap[c];
            }
        }
    }
    let mut reps = vec![0u8; num_classes];
    let mut seen = [false; MAX_BYTE_CLASSES];
    for (b, &cls) in classes.iter().enumerate() {
        let c = cls as usize;
        if !seen[c] {
            seen[c] = true;
            reps[c] = b as u8;
        }
    }
    Some((classes, reps))
}

fn epsilon_closure(
    seeds: &[u16],
    nodes: &[NfaNode],
    allow_start: bool,
    prune_after_match: bool,
    stack: &mut Vec<(u16, bool)>,
) -> (bool, bool, Vec<u16>) {
    let mut visited_normal = [0u64; 3];
    let mut visited_eof = [0u64; 3];
    let mut active = Vec::new();
    let mut is_match = false;
    let mut eof_match = false;
    stack.clear();
    for &s in seeds.iter().rev() {
        stack.push((s, false));
    }
    while let Some((id, crossed_end)) = stack.pop() {
        let idx = id as usize;
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        let visited = if crossed_end {
            &mut visited_eof
        } else {
            &mut visited_normal
        };
        if visited[word] & bit != 0 {
            continue;
        }
        visited[word] |= bit;
        match nodes[idx] {
            NfaNode::Match => {
                eof_match = true;
                if !crossed_end {
                    is_match = true;
                    if prune_after_match {
                        break;
                    }
                }
            }
            NfaNode::ByteClass { .. } => {
                if !crossed_end {
                    active.push(id);
                }
            }
            NfaNode::Split { first, second } => {
                stack.push((second, crossed_end));
                stack.push((first, crossed_end));
            }
            NfaNode::LineStart { next } => {
                if allow_start {
                    stack.push((next, crossed_end));
                }
            }
            NfaNode::LineEnd { next } => {
                stack.push((next, true));
            }
        }
    }
    (is_match, eof_match, active)
}

impl Latin1Dfa {
    pub(crate) fn compile(expression: &Expression, flags: RegExpFlags) -> Option<Box<Self>> {
        let mods = ModifierState::from_flags(flags);
        let unicode = flags.is_unicode();
        if mods.multiline || (unicode && mods.ignore_case) {
            return None;
        }

        // Peel optional outer `^` and `$` anchors when single alternative.
        let mut anchored_start = false;
        let mut anchored_end = false;
        let mut single_slice: Option<&[Term]> = None;
        if expression.alternatives.len() == 1 {
            let mut s = expression.alternatives[0].as_slice();
            if let Some(first) = s.first()
                && first.quantifier.is_none()
                && matches!(first.atom, Atom::LineStart)
            {
                anchored_start = true;
                s = &s[1..];
            }
            if let Some(last) = s.last()
                && last.quantifier.is_none()
                && matches!(last.atom, Atom::LineEnd)
            {
                anchored_end = true;
                s = &s[..s.len() - 1];
            }
            single_slice = Some(s);
        }

        let mut builder = NfaBuilder::new(unicode);
        let match_node = builder.push(NfaNode::Match);
        let nfa_start = match single_slice {
            Some(slice) => builder.compile_seq(slice, mods, match_node),
            None => builder.compile_expr(expression, mods, match_node),
        };
        if builder.failed {
            return None;
        }
        let nodes = builder.nodes;
        let (byte_classes, reps) = compute_byte_classes(&nodes)?;
        let stride = reps.len();
        if stride == 0 {
            return None;
        }

        let prune_after_match = !anchored_end;
        let mut stack = Vec::new();
        // State 0 is always DEAD: (false, false, []).
        let mut state_keys: Vec<(bool, bool, Vec<u16>)> = Vec::new();
        state_keys.push((false, false, Vec::new()));

        let start_zero_key =
            epsilon_closure(&[nfa_start], &nodes, true, prune_after_match, &mut stack);
        let start_zero_raw = if let Some(idx) = state_keys.iter().position(|k| k == &start_zero_key)
        {
            idx as u16
        } else {
            state_keys.push(start_zero_key);
            1u16
        };

        let start_nonzero_raw = if anchored_start {
            start_zero_raw
        } else {
            let start_nz_key =
                epsilon_closure(&[nfa_start], &nodes, false, prune_after_match, &mut stack);
            if let Some(idx) = state_keys.iter().position(|k| k == &start_nz_key) {
                idx as u16
            } else {
                let id = state_keys.len() as u16;
                state_keys.push(start_nz_key);
                id
            }
        };

        let mut raw_trans: Vec<u16> = vec![0u16; state_keys.len() * stride];
        let mut cursor = 1usize;
        let mut next_seeds = Vec::new();
        while cursor < state_keys.len() {
            if state_keys.len() * stride > MAX_TRANSITIONS {
                return None;
            }
            // State 0 has all-zero transitions; expand `cursor`.
            let active_len = state_keys[cursor].2.len();
            if active_len > 0 {
                for (cls, &rep_byte) in reps.iter().enumerate() {
                    next_seeds.clear();
                    for &node_id in &state_keys[cursor].2 {
                        if let NfaNode::ByteClass { mask, next } = nodes[node_id as usize]
                            && mask_contains(&mask, rep_byte)
                        {
                            next_seeds.push(next);
                        }
                    }
                    let target = if next_seeds.is_empty() {
                        0u16
                    } else {
                        let key = epsilon_closure(
                            &next_seeds,
                            &nodes,
                            false,
                            prune_after_match,
                            &mut stack,
                        );
                        if let Some(existing) = state_keys.iter().position(|k| k == &key) {
                            existing as u16
                        } else {
                            if state_keys.len() >= MAX_DFA_STATES
                                || (state_keys.len() + 1) * stride > MAX_TRANSITIONS
                            {
                                return None;
                            }
                            let id = state_keys.len() as u16;
                            state_keys.push(key);
                            raw_trans.resize(state_keys.len() * stride, 0);
                            id
                        }
                    };
                    raw_trans[cursor * stride + cls] = target;
                }
            }
            cursor += 1;
        }

        // Partition states into 4 contiguous buckets:
        // [0]: DEAD
        // [1..match_start]: live non-matching states (may still have eof_match)
        // [match_start..terminal_start]: matching states with outgoing edges
        // [terminal_start..num_states]: terminal matching states (no outgoing edges)
        let num_states = state_keys.len();
        let mut non_match = Vec::new();
        let mut match_live = Vec::new();
        let mut match_term = Vec::new();
        for (idx, (is_match, _eof_match, active)) in state_keys.iter().enumerate().skip(1) {
            if !*is_match {
                non_match.push(idx);
            } else if !anchored_end && active.is_empty() {
                match_term.push(idx);
            } else {
                match_live.push(idx);
            }
        }
        let mut remap = vec![0u16; num_states];
        let mut next_id = 1u16;
        for &old in &non_match {
            remap[old] = next_id;
            next_id += 1;
        }
        let match_start = next_id;
        for &old in &match_live {
            remap[old] = next_id;
            next_id += 1;
        }
        let terminal_start = next_id;
        for &old in &match_term {
            remap[old] = next_id;
            next_id += 1;
        }

        let mut eof_match_mask = 0u128;
        for (old, &(_, eof_m, _)) in state_keys.iter().enumerate().skip(1) {
            if eof_m {
                eof_match_mask |= 1u128 << remap[old];
            }
        }

        let mut transitions = vec![0u16; num_states * stride];
        for old in 0..num_states {
            let new_s = remap[old] as usize;
            let src = &raw_trans[old * stride..(old + 1) * stride];
            let dst = &mut transitions[new_s * stride..(new_s + 1) * stride];
            for cls in 0..stride {
                dst[cls] = remap[src[cls] as usize];
            }
        }

        Some(Box::new(Self {
            byte_classes,
            transitions: transitions.into_boxed_slice(),
            stride: stride as u16,
            start_zero: remap[start_zero_raw as usize],
            start_nonzero: remap[start_nonzero_raw as usize],
            match_start,
            terminal_start,
            eof_match_mask,
            anchored_start,
            anchored_end,
        }))
    }

    pub(crate) fn owned_bytes(&self) -> usize {
        size_of::<Self>() + core::mem::size_of_val(&*self.transitions)
    }

    #[inline(always)]
    const fn is_eof_match(&self, state: u16) -> bool {
        ((self.eof_match_mask >> state) & 1) != 0
    }

    #[inline]
    pub(crate) const fn matches_empty_at_start(&self) -> bool {
        (!self.anchored_end
            && (self.start_zero >= self.match_start || self.start_nonzero >= self.match_start))
            || self.is_eof_match(self.start_zero)
            || self.is_eof_match(self.start_nonzero)
    }

    /// Run the anchored LeftmostFirst DFA starting at `start` (without interrupt
    /// polling — caller ensures bounded length or polls between chunks).
    #[inline]
    pub(crate) fn match_at_short(&self, input: &[u8], start: usize) -> Option<usize> {
        let mut state = if start == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        let classes = &self.byte_classes;
        let trans = &*self.transitions;
        let stride = self.stride as usize;
        if self.anchored_end {
            let mut pos = start;
            while pos < input.len() {
                state = trans[state as usize * stride + classes[input[pos] as usize] as usize];
                if state == 0 {
                    return None;
                }
                pos += 1;
            }
            return self.is_eof_match(state).then_some(pos);
        }
        let mut last_match = (state >= self.match_start).then_some(start);
        if state >= self.terminal_start {
            return last_match;
        }
        let mut pos = start;
        while pos < input.len() {
            state = trans[state as usize * stride + classes[input[pos] as usize] as usize];
            pos += 1;
            if state == 0 {
                return last_match;
            }
            if state >= self.match_start {
                last_match = Some(pos);
                if state >= self.terminal_start {
                    return last_match;
                }
            }
        }
        if self.is_eof_match(state) {
            return Some(pos);
        }
        last_match
    }

    /// Run the anchored LeftmostFirst DFA starting at `start`, charging `poller`
    /// on long inputs.
    #[inline]
    fn match_at(
        &self,
        input: &[u8],
        start: usize,
        poller: &mut FastPoller<'_>,
    ) -> Result<Option<usize>, ExecutionStop> {
        let rem = input.len() - start;
        if rem < poller.remaining as usize {
            if rem > 0 {
                poller.remaining -= rem as u32;
            }
            return Ok(self.match_at_short(input, start));
        }
        let mut state = if start == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        let classes = &self.byte_classes;
        let trans = &*self.transitions;
        let stride = self.stride as usize;
        let mut pos = start;
        if self.anchored_end {
            while pos < input.len() {
                let chunk_end = input
                    .len()
                    .min(pos.saturating_add(poller.remaining as usize));
                let mut q = pos;
                while q < chunk_end {
                    state = trans[state as usize * stride + classes[input[q] as usize] as usize];
                    q += 1;
                    if state == 0 {
                        poller.advance((q - pos) as u32)?;
                        return Ok(None);
                    }
                }
                poller.advance((q - pos) as u32)?;
                pos = q;
            }
            return Ok(self.is_eof_match(state).then_some(pos));
        }
        let mut last_match = (state >= self.match_start).then_some(start);
        if state >= self.terminal_start {
            return Ok(last_match);
        }
        while pos < input.len() {
            let chunk_end = input
                .len()
                .min(pos.saturating_add(poller.remaining as usize));
            let mut q = pos;
            while q < chunk_end {
                state = trans[state as usize * stride + classes[input[q] as usize] as usize];
                q += 1;
                if state == 0 {
                    poller.advance((q - pos) as u32)?;
                    return Ok(last_match);
                }
                if state >= self.match_start {
                    last_match = Some(q);
                    if state >= self.terminal_start {
                        poller.advance((q - pos) as u32)?;
                        return Ok(last_match);
                    }
                }
            }
            poller.advance((q - pos) as u32)?;
            pos = q;
        }
        if self.is_eof_match(state) {
            return Ok(Some(pos));
        }
        Ok(last_match)
    }

    /// Find the leftmost-first match in `input[start..]`, respecting `fixed_start`
    /// (`sticky || anchored`) and using `search`'s SIMD prefilters when available.
    #[inline]
    pub(crate) fn find_from(
        &self,
        input: &[u8],
        start: usize,
        fixed_start: bool,
        search: &SearchPlan,
        poller: &mut FastPoller<'_>,
    ) -> Result<Option<Range<usize>>, ExecutionStop> {
        let mut candidate = start;
        if self.anchored_start && candidate != 0 {
            return Ok(None);
        }
        let fixed = fixed_start || self.anchored_start;
        if let Some(max_len) = search.end_anchored_max_len {
            let min_cand = input.len().saturating_sub(max_len);
            if candidate < min_cand {
                if fixed {
                    return Ok(None);
                }
                candidate = min_cand;
            }
        }
        if search.minimum > input.len() - candidate {
            return Ok(None);
        }
        let init_state = if candidate == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        if fixed || (!self.anchored_end && init_state >= self.match_start) {
            return Ok(self
                .match_at(input, candidate, poller)?
                .map(|end| candidate..end));
        }
        if candidate == 0 && self.start_zero != self.start_nonzero {
            if let Some(end) = self.match_at(input, 0, poller)? {
                return Ok(Some(0..end));
            }
            if input.is_empty() {
                return Ok(None);
            }
            candidate = 1;
        }

        // Unanchored search: combine required-literal / SIMD first-byte prefilter
        // with direct start-row scanning.
        let mut next_req_pos: Option<usize> = None;
        if let Some(required) = &search.required {
            let search_start = candidate.saturating_add(required.min_prefix);
            let Some(pos) = find_required_latin1(
                input,
                required,
                search_start,
                input.len().saturating_sub(required.units.len()),
                poller,
            )?
            else {
                return Ok(None);
            };
            next_req_pos = Some(pos);
            if let Some(prefix) = required.max_prefix {
                let lower = pos.saturating_sub(prefix);
                if candidate < lower {
                    candidate = lower;
                }
            }
        }

        let use_first_fast = search.minimum > 0
            && !matches!(
                search.first_fast,
                crate::compiler::search::FirstFast::Any
                    | crate::compiler::search::FirstFast::Bitmap
                    | crate::compiler::search::FirstFast::None
            );

        let classes = &self.byte_classes;
        let trans = &*self.transitions;
        let stride = self.stride as usize;
        let start_row = &trans
            [self.start_nonzero as usize * stride..(self.start_nonzero as usize + 1) * stride];

        loop {
            if let Some(required) = &search.required
                && let Some(req_pos) = next_req_pos
                && candidate.saturating_add(required.min_prefix) > req_pos
            {
                let search_start = candidate.saturating_add(required.min_prefix);
                let Some(pos) = find_required_latin1(
                    input,
                    required,
                    search_start,
                    input.len().saturating_sub(required.units.len()),
                    poller,
                )?
                else {
                    return Ok(None);
                };
                next_req_pos = Some(pos);
                if let Some(prefix) = required.max_prefix {
                    let lower = pos.saturating_sub(prefix);
                    if candidate < lower {
                        candidate = lower;
                    }
                }
            }

            if search.minimum > input.len() - candidate {
                return Ok(None);
            }

            let scan_limit = (input.len() - search.minimum)
                .saturating_add(1)
                .min(input.len());

            if use_first_fast {
                if candidate < scan_limit && !search.first.contains_byte(input[candidate]) {
                    let Some(next_cand) = skip_first_latin1(
                        input,
                        &search.first,
                        search.first_fast,
                        candidate,
                        scan_limit,
                        poller,
                    )?
                    else {
                        return Ok(None);
                    };
                    candidate = next_cand;
                    if let Some(required) = &search.required
                        && let Some(req_pos) = next_req_pos
                        && candidate.saturating_add(required.min_prefix) > req_pos
                    {
                        continue;
                    }
                }
                if search.minimum > input.len() - candidate {
                    return Ok(None);
                }
                if let Some(end) = self.match_at(input, candidate, poller)? {
                    return Ok(Some(candidate..end));
                }
                if candidate == input.len() {
                    return Ok(None);
                }
                candidate += 1;
                continue;
            }

            // Fast start-row scan: skip every byte with dead transition from `start_nonzero`
            // without calling `match_at` or `skip_first_latin1`.
            let mut pos = candidate;
            let mut hit_state = 0u16;
            while pos < scan_limit {
                let chunk_end = scan_limit.min(pos.saturating_add(poller.remaining as usize));
                let mut q = pos;
                while q < chunk_end {
                    let st = start_row[classes[input[q] as usize] as usize];
                    if st != 0 {
                        hit_state = st;
                        break;
                    }
                    q += 1;
                }
                let advanced = (q - pos) + usize::from(hit_state != 0);
                if advanced > 0 {
                    poller.advance(advanced as u32)?;
                }
                pos = q;
                if hit_state != 0 {
                    break;
                }
            }
            if hit_state == 0 {
                // Only EOF could still match (if `search.minimum == 0` and eof_match).
                if search.minimum == 0
                    && let Some(end) = self.match_at(input, input.len(), poller)?
                {
                    return Ok(Some(input.len()..end));
                }
                return Ok(None);
            }
            candidate = pos;
            if let Some(required) = &search.required
                && let Some(req_pos) = next_req_pos
                && candidate.saturating_add(required.min_prefix) > req_pos
            {
                continue;
            }
            // Already transitioned past `input[candidate]` into `hit_state`!
            if !self.anchored_end {
                let mut state = hit_state;
                let mut p = candidate + 1;
                let mut last_match = (state >= self.match_start).then_some(p);
                if state >= self.terminal_start {
                    return Ok(Some(candidate..p));
                }
                while p < input.len() {
                    let chunk_end = input.len().min(p.saturating_add(poller.remaining as usize));
                    let mut q = p;
                    let mut done = false;
                    while q < chunk_end {
                        state =
                            trans[state as usize * stride + classes[input[q] as usize] as usize];
                        q += 1;
                        if state == 0 {
                            done = true;
                            break;
                        }
                        if state >= self.match_start {
                            last_match = Some(q);
                            if state >= self.terminal_start {
                                done = true;
                                break;
                            }
                        }
                    }
                    poller.advance((q - p) as u32)?;
                    p = q;
                    if done {
                        break;
                    }
                }
                if state != 0 && p == input.len() && self.is_eof_match(state) {
                    return Ok(Some(candidate..p));
                }
                if let Some(end) = last_match {
                    return Ok(Some(candidate..end));
                }
            } else if let Some(end) = self.match_at(input, candidate, poller)? {
                return Ok(Some(candidate..end));
            }
            candidate += 1;
        }
    }

    /// Uninterrupted fast search on Latin-1 input (avoids `Poller`/vtable
    /// overhead when the caller bounds length to `INTERRUPT_POLL_INTERVAL`).
    #[inline]
    pub(crate) fn find_from_unpolled(
        &self,
        input: &[u8],
        start: usize,
        fixed_start: bool,
        search: &SearchPlan,
    ) -> Option<Range<usize>> {
        let mut candidate = start;
        if self.anchored_start && candidate != 0 {
            return None;
        }
        let fixed = fixed_start || self.anchored_start;
        if let Some(max_len) = search.end_anchored_max_len {
            let min_cand = input.len().saturating_sub(max_len);
            if candidate < min_cand {
                if fixed {
                    return None;
                }
                candidate = min_cand;
            }
        }
        if search.minimum > input.len() - candidate {
            return None;
        }
        let init_state = if candidate == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        if fixed || (!self.anchored_end && init_state >= self.match_start) {
            return self
                .match_at_short(input, candidate)
                .map(|end| candidate..end);
        }
        if candidate == 0 && self.start_zero != self.start_nonzero {
            if let Some(end) = self.match_at_short(input, 0) {
                return Some(0..end);
            }
            if input.is_empty() {
                return None;
            }
            candidate = 1;
        }

        let mut next_req_pos: Option<usize> = None;
        if let Some(required) = &search.required {
            let search_start = candidate.saturating_add(required.min_prefix);
            let pos = crate::fast_exec::find_required_latin1_unpolled(
                input,
                required,
                search_start,
                input.len().saturating_sub(required.units.len()),
            )?;
            next_req_pos = Some(pos);
            if let Some(prefix) = required.max_prefix {
                let lower = pos.saturating_sub(prefix);
                if candidate < lower {
                    candidate = lower;
                }
            }
        }

        let use_first_fast = search.minimum > 0
            && !matches!(
                search.first_fast,
                crate::compiler::search::FirstFast::Any
                    | crate::compiler::search::FirstFast::Bitmap
                    | crate::compiler::search::FirstFast::None
            );

        let classes = &self.byte_classes;
        let trans = &*self.transitions;
        let stride = self.stride as usize;
        let start_row = &trans
            [self.start_nonzero as usize * stride..(self.start_nonzero as usize + 1) * stride];

        loop {
            if let Some(required) = &search.required
                && let Some(req_pos) = next_req_pos
                && candidate.saturating_add(required.min_prefix) > req_pos
            {
                let search_start = candidate.saturating_add(required.min_prefix);
                let pos = crate::fast_exec::find_required_latin1_unpolled(
                    input,
                    required,
                    search_start,
                    input.len().saturating_sub(required.units.len()),
                )?;
                next_req_pos = Some(pos);
                if let Some(prefix) = required.max_prefix {
                    let lower = pos.saturating_sub(prefix);
                    if candidate < lower {
                        candidate = lower;
                    }
                }
            }

            if search.minimum > input.len() - candidate {
                return None;
            }

            let scan_limit = (input.len() - search.minimum)
                .saturating_add(1)
                .min(input.len());

            if use_first_fast {
                if candidate < scan_limit && !search.first.contains_byte(input[candidate]) {
                    let next_cand = crate::fast_exec::skip_first_latin1_unpolled(
                        input,
                        &search.first,
                        search.first_fast,
                        candidate,
                        scan_limit,
                    )?;
                    candidate = next_cand;
                    if let Some(required) = &search.required
                        && let Some(req_pos) = next_req_pos
                        && candidate.saturating_add(required.min_prefix) > req_pos
                    {
                        continue;
                    }
                }
                if search.minimum > input.len() - candidate {
                    return None;
                }
                if let Some(end) = self.match_at_short(input, candidate) {
                    return Some(candidate..end);
                }
                if candidate == input.len() {
                    return None;
                }
                candidate += 1;
                continue;
            }

            let mut pos = candidate;
            let mut hit_state = 0u16;
            while pos < scan_limit {
                let st = start_row[classes[input[pos] as usize] as usize];
                if st != 0 {
                    hit_state = st;
                    break;
                }
                pos += 1;
            }
            if hit_state == 0 {
                if search.minimum == 0
                    && let Some(end) = self.match_at_short(input, input.len())
                {
                    return Some(input.len()..end);
                }
                return None;
            }
            candidate = pos;
            if let Some(required) = &search.required
                && let Some(req_pos) = next_req_pos
                && candidate.saturating_add(required.min_prefix) > req_pos
            {
                continue;
            }
            if !self.anchored_end {
                let mut state = hit_state;
                let mut p = candidate + 1;
                let mut last_match = (state >= self.match_start).then_some(p);
                if state >= self.terminal_start {
                    return Some(candidate..p);
                }
                while p < input.len() {
                    state = trans[state as usize * stride + classes[input[p] as usize] as usize];
                    p += 1;
                    if state == 0 {
                        break;
                    }
                    if state >= self.match_start {
                        last_match = Some(p);
                        if state >= self.terminal_start {
                            return Some(candidate..p);
                        }
                    }
                }
                if state != 0 && p == input.len() && self.is_eof_match(state) {
                    return Some(candidate..p);
                }
                if let Some(end) = last_match {
                    return Some(candidate..end);
                }
            } else if let Some(end) = self.match_at_short(input, candidate) {
                return Some(candidate..end);
            }
            candidate += 1;
        }
    }
}
