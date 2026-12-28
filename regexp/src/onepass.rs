//! General Single-Pass Capture-Recording Latin-1 DFA (`OnePassDfa`).
//!
//! For any Latin-1-eligible capturing pattern (`2 <= capture_count <= 16`)
//! without backreferences, lookarounds, word boundaries, multiline anchors, or
//! repeated capturing groups where every reachable state has at most one
//! unambiguous byte-class transition, compiles a compact deterministic table
//! that records capture slots in a single linear pass with zero backtracking
//! stack, zero undo log, and zero bytecode dispatch.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use crate::compiler::search::SearchPlan;
use crate::compiler::{
    Atom, Expression, ModifierState, Sequence, Term, latin1_class_bitmap, space_ranges,
};
use crate::executor::{ExecutionStop, Poller};
use crate::fast_exec::{
    find_required_latin1, find_required_latin1_unpolled, skip_first_latin1,
    skip_first_latin1_unpolled,
};
use crate::flags::RegExpFlags;
use crate::unicode::case::regexp_canonicalize;

const MAX_NFA_NODES: usize = 160;
const MAX_BYTE_CLASSES: usize = 48;
const MAX_STATES: usize = 64;
const MAX_TRANSITIONS: usize = 1024;
const MAX_UNROLL: u32 = 16;
const MAX_CAPTURES: u8 = 16;

type FastPoller<'a> = Poller<'a, dyn FnMut() -> Result<u32, ExecutionStop> + 'a>;

#[derive(Clone, Copy, Debug)]
enum OpNfa {
    Match,
    ByteClass { mask: [u64; 4], next: u16 },
    Split { first: u16, second: u16 },
    Save { slot: u8, next: u16 },
    LineStart { next: u16 },
    LineEnd { next: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StateInfo {
    is_match: bool,
    eof_match: bool,
    is_terminal: bool,
    match_slots: u32,
    eof_match_slots: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OnePassDfa {
    byte_classes: [u8; 256],
    next_state: Box<[u16]>,
    trans_slots: Box<[u32]>,
    states: Box<[StateInfo]>,
    stride: u16,
    start_zero: u16,
    start_nonzero: u16,
    capture_count: u8,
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

fn atom_has_captures(atom: &Atom) -> bool {
    match atom {
        Atom::Group {
            capture,
            expression,
            ..
        } => {
            capture.is_some()
                || expression
                    .alternatives
                    .iter()
                    .any(|seq| seq.iter().any(|t| atom_has_captures(&t.atom)))
        }
        _ => false,
    }
}

struct OpNfaBuilder {
    nodes: Vec<OpNfa>,
    unicode: bool,
    failed: bool,
}

impl OpNfaBuilder {
    fn new(unicode: bool) -> Self {
        Self {
            nodes: Vec::new(),
            unicode,
            failed: false,
        }
    }

    fn push(&mut self, node: OpNfa) -> u16 {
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
                Some(rest) => self.push(OpNfa::Split {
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
                // Capturing groups repeated > 1 times need ECMAScript per-iteration
                // capture resets; optional (`?`) empty-matchable capturing groups
                // need ECMAScript zero-width advance checks (`/(a*)?/.exec("")`).
                if atom_has_captures(&term.atom)
                    && (q.maximum != Some(1)
                        || (q.minimum == 0 && atom_can_match_empty(&term.atom)))
                {
                    self.failed = true;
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
                                self.push(OpNfa::Split {
                                    first: body,
                                    second: next,
                                })
                            } else {
                                self.push(OpNfa::Split {
                                    first: next,
                                    second: body,
                                })
                            };
                        }
                        tail
                    }
                    None => {
                        if atom_can_match_empty(&term.atom) {
                            self.failed = true;
                            return next;
                        }
                        let split = self.push(OpNfa::Split {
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
                            OpNfa::Split {
                                first: body,
                                second: next,
                            }
                        } else {
                            OpNfa::Split {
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
                self.push(OpNfa::ByteClass { mask, next })
            }
            Atom::Dot => {
                let mask = dot_latin1_mask(mods.dot_all);
                self.push(OpNfa::ByteClass { mask, next })
            }
            Atom::Space { inverted } => {
                let mask = latin1_class_bitmap(&space_ranges(), *inverted, false, false);
                self.push(OpNfa::ByteClass { mask, next })
            }
            Atom::Class(class) => {
                if !class.strings.is_empty() || (self.unicode && mods.ignore_case) {
                    self.failed = true;
                    return next;
                }
                let mask =
                    latin1_class_bitmap(&class.ranges, class.inverted, mods.ignore_case, false);
                self.push(OpNfa::ByteClass { mask, next })
            }
            Atom::Group {
                capture,
                modifiers,
                expression,
            } => {
                let inner_mods = modifiers.unwrap_or(mods);
                if self.unicode && inner_mods.ignore_case {
                    self.failed = true;
                    return next;
                }
                match capture {
                    Some(cap) => {
                        let c = *cap;
                        if c == 0 || c >= MAX_CAPTURES {
                            self.failed = true;
                            return next;
                        }
                        let end_node = self.push(OpNfa::Save {
                            slot: c * 2 + 1,
                            next,
                        });
                        let body = self.compile_expr(expression, inner_mods, end_node);
                        self.push(OpNfa::Save {
                            slot: c * 2,
                            next: body,
                        })
                    }
                    None => self.compile_expr(expression, inner_mods, next),
                }
            }
            Atom::LineStart => {
                if mods.multiline {
                    self.failed = true;
                    return next;
                }
                self.push(OpNfa::LineStart { next })
            }
            Atom::LineEnd => {
                if mods.multiline {
                    self.failed = true;
                    return next;
                }
                self.push(OpNfa::LineEnd { next })
            }
            Atom::WordBoundary { .. } | Atom::BackReference { .. } | Atom::LookAround { .. } => {
                self.failed = true;
                next
            }
        }
    }
}

fn compute_byte_classes(nodes: &[OpNfa]) -> Option<([u8; 256], Vec<u8>)> {
    let mut masks: Vec<[u64; 4]> = Vec::new();
    for node in nodes {
        if let OpNfa::ByteClass { mask, .. } = *node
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

struct ExpandResult {
    trans: Vec<Option<(u16, u32)>>,
    uncond_match: Option<u32>,
    eof_match: Option<u32>,
}

/// Explore all epsilon paths from `start_node` in exact ECMAScript leftmost-first
/// order. Returns `None` if any ambiguity or cycle violates the one-pass property.
fn expand_onepass_state(
    start_node: u16,
    allow_start: bool,
    nodes: &[OpNfa],
    reps: &[u8],
) -> Option<ExpandResult> {
    let stride = reps.len();
    let mut trans: Vec<Option<(u16, u32)>> = vec![None; stride];
    let mut uncond_match: Option<u32> = None;
    let mut eof_match: Option<u32> = None;

    // DFS stack entries: (node_id, slot_mask, crossed_line_end, visited_in_path)
    // Reject any epsilon cycle or multiple distinct paths to the same byte class.
    let mut stack: Vec<(u16, u32, bool, [u64; 3])> = Vec::new();
    stack.push((start_node, 0, false, [0; 3]));

    while let Some((id, slots, crossed_end, mut path_seen)) = stack.pop() {
        let idx = id as usize;
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        if path_seen[word] & bit != 0 {
            return None;
        }
        path_seen[word] |= bit;

        // Once an unconditional Match has been reached earlier in leftmost-first
        // priority, lower-priority branches can never execute at this position.
        if uncond_match.is_some() {
            break;
        }

        match nodes[idx] {
            OpNfa::Match => {
                if !crossed_end {
                    uncond_match = Some(slots);
                    if eof_match.is_none() {
                        eof_match = Some(slots);
                    }
                    // Prune lower-priority branches after unconditional match.
                    break;
                } else if eof_match.is_none() {
                    eof_match = Some(slots);
                }
            }
            OpNfa::Save { slot, next } => {
                let sbit = 1u32 << slot;
                if slots & sbit != 0 {
                    return None;
                }
                stack.push((next, slots | sbit, crossed_end, path_seen));
            }
            OpNfa::LineStart { next } => {
                if allow_start {
                    stack.push((next, slots, crossed_end, path_seen));
                }
            }
            OpNfa::LineEnd { next } => {
                stack.push((next, slots, true, path_seen));
            }
            OpNfa::Split { first, second } => {
                stack.push((second, slots, crossed_end, path_seen));
                stack.push((first, slots, crossed_end, path_seen));
            }
            OpNfa::ByteClass { mask, next } => {
                if crossed_end {
                    // Cannot consume a byte after `$` (non-multiline end-of-input).
                    continue;
                }
                for (cls, &rep_byte) in reps.iter().enumerate() {
                    if mask_contains(&mask, rep_byte) {
                        if trans[cls].is_some() {
                            // Ambiguous transition on this byte class -> not one-pass!
                            return None;
                        }
                        trans[cls] = Some((next, slots));
                    }
                }
            }
        }
    }

    Some(ExpandResult {
        trans,
        uncond_match,
        eof_match,
    })
}

#[inline(always)]
fn apply_slot_mask(slots: &mut [u32; 32], mut mask: u32, pos: u32) {
    while mask != 0 {
        let idx = mask.trailing_zeros() as usize;
        slots[idx] = pos;
        mask &= mask - 1;
    }
}

impl OnePassDfa {
    pub(crate) fn compile(
        expression: &Expression,
        flags: RegExpFlags,
        capture_count: u8,
    ) -> Option<Box<Self>> {
        if !(2..=MAX_CAPTURES).contains(&capture_count) {
            return None;
        }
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

        let mut builder = OpNfaBuilder::new(unicode);
        let match_node = builder.push(OpNfa::Match);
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

        // State 0 is DEAD. Each DFA state key is `(nfa_node, allow_start)`.
        let mut keys: Vec<(u16, bool)> = Vec::new();
        keys.push((u16::MAX, false)); // state 0 = DEAD
        let mut states: Vec<StateInfo> = vec![StateInfo {
            is_match: false,
            eof_match: false,
            is_terminal: false,
            match_slots: 0,
            eof_match_slots: 0,
        }];
        let mut next_state: Vec<u16> = vec![0; stride];
        let mut trans_slots: Vec<u32> = vec![0; stride];

        let has_internal_start = nodes.iter().any(|n| matches!(n, OpNfa::LineStart { .. }));

        let start_zero = 1u16;
        keys.push((nfa_start, true));
        states.push(states[0]);
        next_state.resize(keys.len() * stride, 0);
        trans_slots.resize(keys.len() * stride, 0);

        let start_nonzero = if has_internal_start && !anchored_start {
            let id = keys.len() as u16;
            keys.push((nfa_start, false));
            states.push(states[0]);
            next_state.resize(keys.len() * stride, 0);
            trans_slots.resize(keys.len() * stride, 0);
            id
        } else {
            start_zero
        };

        let mut cursor = 1usize;
        while cursor < keys.len() {
            if keys.len() * stride > MAX_TRANSITIONS {
                return None;
            }
            let (node_id, allow_start) = keys[cursor];
            let expanded = expand_onepass_state(node_id, allow_start, &nodes, &reps)?;

            let mut any_edge = false;
            for (cls, entry) in expanded.trans.into_iter().enumerate() {
                if let Some((target_nfa, s_mask)) = entry {
                    any_edge = true;
                    // After consuming >= 1 byte, `allow_start` is always false.
                    let key = (target_nfa, false);
                    let target_id = if let Some(existing) = keys.iter().position(|k| *k == key) {
                        existing as u16
                    } else {
                        if keys.len() >= MAX_STATES || (keys.len() + 1) * stride > MAX_TRANSITIONS {
                            return None;
                        }
                        let id = keys.len() as u16;
                        keys.push(key);
                        states.push(states[0]);
                        next_state.resize(keys.len() * stride, 0);
                        trans_slots.resize(keys.len() * stride, 0);
                        id
                    };
                    next_state[cursor * stride + cls] = target_id;
                    trans_slots[cursor * stride + cls] = s_mask;
                }
            }

            let is_match = !anchored_end && expanded.uncond_match.is_some();
            let eof_match = expanded.eof_match.is_some();
            let match_slots = expanded.uncond_match.unwrap_or(0);
            let eof_match_slots = expanded.eof_match.unwrap_or(0);
            states[cursor] = StateInfo {
                is_match,
                eof_match,
                is_terminal: is_match
                    && !any_edge
                    && (!eof_match || eof_match_slots == match_slots),
                match_slots,
                eof_match_slots,
            };
            cursor += 1;
        }

        Some(Box::new(Self {
            byte_classes,
            next_state: next_state.into_boxed_slice(),
            trans_slots: trans_slots.into_boxed_slice(),
            states: states.into_boxed_slice(),
            stride: stride as u16,
            start_zero,
            start_nonzero,
            capture_count,
            anchored_start,
            anchored_end,
        }))
    }

    pub(crate) fn owned_bytes(&self) -> usize {
        size_of::<Self>()
            + core::mem::size_of_val(&*self.next_state)
            + core::mem::size_of_val(&*self.trans_slots)
            + core::mem::size_of_val(&*self.states)
    }

    #[inline]
    fn match_at_unpolled(
        &self,
        input: &[u8],
        start: usize,
        out: &mut [Option<usize>],
    ) -> Option<usize> {
        let mut state = if start == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        let classes = &self.byte_classes;
        let next_tbl = &*self.next_state;
        let slot_tbl = &*self.trans_slots;
        let states = &*self.states;
        let stride = self.stride as usize;
        let nslots = usize::from(self.capture_count) * 2;

        let mut live = [u32::MAX; 32];
        let mut matched = [u32::MAX; 32];
        let mut matched_end: Option<usize> = None;

        let s0 = states[state as usize];
        if s0.is_match {
            matched_end = Some(start);
            matched[..nslots].copy_from_slice(&live[..nslots]);
            if s0.match_slots != 0 {
                apply_slot_mask(&mut matched, s0.match_slots, start as u32);
            }
            if s0.is_terminal {
                return Self::commit(start, start, &matched, nslots, out);
            }
        }

        let mut pos = start;
        while pos < input.len() {
            let idx = state as usize * stride + classes[input[pos] as usize] as usize;
            let next = next_tbl[idx];
            if next == 0 {
                break;
            }
            let smask = slot_tbl[idx];
            if smask != 0 {
                apply_slot_mask(&mut live, smask, pos as u32);
            }
            state = next;
            pos += 1;
            let info = states[state as usize];
            if info.is_match {
                matched_end = Some(pos);
                matched[..nslots].copy_from_slice(&live[..nslots]);
                if info.match_slots != 0 {
                    apply_slot_mask(&mut matched, info.match_slots, pos as u32);
                }
                if info.is_terminal {
                    return Self::commit(start, pos, &matched, nslots, out);
                }
            }
        }

        if pos == input.len() {
            let info = states[state as usize];
            if info.eof_match {
                matched[..nslots].copy_from_slice(&live[..nslots]);
                if info.eof_match_slots != 0 {
                    apply_slot_mask(&mut matched, info.eof_match_slots, pos as u32);
                }
                return Self::commit(start, pos, &matched, nslots, out);
            }
        }

        matched_end.and_then(|end| Self::commit(start, end, &matched, nslots, out))
    }

    #[inline]
    fn match_at_polled(
        &self,
        input: &[u8],
        start: usize,
        poller: &mut FastPoller<'_>,
        out: &mut [Option<usize>],
    ) -> Result<Option<usize>, ExecutionStop> {
        let rem = input.len() - start;
        if rem < poller.remaining as usize {
            if rem > 0 {
                poller.remaining -= rem as u32;
            }
            return Ok(self.match_at_unpolled(input, start, out));
        }
        let mut state = if start == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        let classes = &self.byte_classes;
        let next_tbl = &*self.next_state;
        let slot_tbl = &*self.trans_slots;
        let states = &*self.states;
        let stride = self.stride as usize;
        let nslots = usize::from(self.capture_count) * 2;

        let mut live = [u32::MAX; 32];
        let mut matched = [u32::MAX; 32];
        let mut matched_end: Option<usize> = None;

        let s0 = states[state as usize];
        if s0.is_match {
            matched_end = Some(start);
            matched[..nslots].copy_from_slice(&live[..nslots]);
            if s0.match_slots != 0 {
                apply_slot_mask(&mut matched, s0.match_slots, start as u32);
            }
            if s0.is_terminal {
                return Ok(Self::commit(start, start, &matched, nslots, out));
            }
        }

        let mut pos = start;
        while pos < input.len() {
            let chunk_end = input
                .len()
                .min(pos.saturating_add(poller.remaining as usize));
            let mut q = pos;
            let mut stopped = false;
            while q < chunk_end {
                let idx = state as usize * stride + classes[input[q] as usize] as usize;
                let next = next_tbl[idx];
                if next == 0 {
                    stopped = true;
                    break;
                }
                let smask = slot_tbl[idx];
                if smask != 0 {
                    apply_slot_mask(&mut live, smask, q as u32);
                }
                state = next;
                q += 1;
                let info = states[state as usize];
                if info.is_match {
                    matched_end = Some(q);
                    matched[..nslots].copy_from_slice(&live[..nslots]);
                    if info.match_slots != 0 {
                        apply_slot_mask(&mut matched, info.match_slots, q as u32);
                    }
                    if info.is_terminal {
                        poller.advance((q - pos) as u32)?;
                        return Ok(Self::commit(start, q, &matched, nslots, out));
                    }
                }
            }
            let scanned = q - pos;
            if scanned > 0 {
                poller.advance(scanned as u32)?;
            }
            pos = q;
            if stopped {
                break;
            }
        }

        if pos == input.len() {
            let info = states[state as usize];
            if info.eof_match {
                matched[..nslots].copy_from_slice(&live[..nslots]);
                if info.eof_match_slots != 0 {
                    apply_slot_mask(&mut matched, info.eof_match_slots, pos as u32);
                }
                return Ok(Self::commit(start, pos, &matched, nslots, out));
            }
        }

        Ok(matched_end.and_then(|end| Self::commit(start, end, &matched, nslots, out)))
    }

    #[inline(always)]
    fn commit(
        start: usize,
        end: usize,
        matched: &[u32; 32],
        nslots: usize,
        out: &mut [Option<usize>],
    ) -> Option<usize> {
        out[0] = Some(start);
        out[1] = Some(end);
        for i in 2..nslots {
            let v = matched[i];
            out[i] = (v != u32::MAX).then_some(v as usize);
        }
        Some(end)
    }

    /// Unpolled search for bounded-length inputs (`<= INTERRUPT_POLL_INTERVAL`).
    pub(crate) fn exec_unpolled(
        &self,
        input: &[u8],
        start: usize,
        fixed_start: bool,
        search: &SearchPlan,
        out: &mut [Option<usize>],
    ) -> Option<Range<usize>> {
        debug_assert!(input.len() < u32::MAX as usize);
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
        let start_state = if candidate == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        if fixed || (!self.anchored_end && self.states[start_state as usize].is_match) {
            return self
                .match_at_unpolled(input, candidate, out)
                .map(|end| candidate..end);
        }

        // If `start_zero != start_nonzero` and `candidate == 0`, try position 0 first.
        if candidate == 0 && self.start_zero != self.start_nonzero {
            if let Some(end) = self.match_at_unpolled(input, 0, out) {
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
            let pos = find_required_latin1_unpolled(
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
        let stride = self.stride as usize;
        let start_row = &self.next_state
            [self.start_nonzero as usize * stride..(self.start_nonzero as usize + 1) * stride];

        loop {
            if let Some(required) = &search.required
                && let Some(req_pos) = next_req_pos
                && candidate.saturating_add(required.min_prefix) > req_pos
            {
                let search_start = candidate.saturating_add(required.min_prefix);
                let pos = find_required_latin1_unpolled(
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
                    candidate = skip_first_latin1_unpolled(
                        input,
                        &search.first,
                        search.first_fast,
                        candidate,
                        scan_limit,
                    )?;
                    if let Some(required) = &search.required
                        && let Some(req_pos) = next_req_pos
                        && candidate.saturating_add(required.min_prefix) > req_pos
                    {
                        continue;
                    }
                }
            } else {
                let mut pos = candidate;
                while pos < scan_limit && start_row[classes[input[pos] as usize] as usize] == 0 {
                    pos += 1;
                }
                if pos == scan_limit {
                    if search.minimum == 0
                        && let Some(end) = self.match_at_unpolled(input, input.len(), out)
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
            }

            if search.minimum > input.len() - candidate {
                return None;
            }
            if let Some(end) = self.match_at_unpolled(input, candidate, out) {
                return Some(candidate..end);
            }
            if candidate == input.len() {
                return None;
            }
            candidate += 1;
        }
    }

    /// Polled search for arbitrary-length inputs.
    pub(crate) fn exec_polled(
        &self,
        input: &[u8],
        start: usize,
        fixed_start: bool,
        search: &SearchPlan,
        poller: &mut FastPoller<'_>,
        out: &mut [Option<usize>],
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
        let start_state = if candidate == 0 {
            self.start_zero
        } else {
            self.start_nonzero
        };
        if fixed || (!self.anchored_end && self.states[start_state as usize].is_match) {
            return Ok(self
                .match_at_polled(input, candidate, poller, out)?
                .map(|end| candidate..end));
        }

        if candidate == 0 && self.start_zero != self.start_nonzero {
            if let Some(end) = self.match_at_polled(input, 0, poller, out)? {
                return Ok(Some(0..end));
            }
            if input.is_empty() {
                return Ok(None);
            }
            candidate = 1;
        }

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
        let stride = self.stride as usize;
        let start_row = &self.next_state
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
            } else {
                let mut pos = candidate;
                let mut hit = false;
                while pos < scan_limit {
                    let chunk_end = scan_limit.min(pos.saturating_add(poller.remaining as usize));
                    let mut q = pos;
                    while q < chunk_end {
                        if start_row[classes[input[q] as usize] as usize] != 0 {
                            hit = true;
                            break;
                        }
                        q += 1;
                    }
                    let advanced = (q - pos) + usize::from(hit);
                    if advanced > 0 {
                        poller.advance(advanced as u32)?;
                    }
                    pos = q;
                    if hit {
                        break;
                    }
                }
                if !hit {
                    if search.minimum == 0
                        && let Some(end) = self.match_at_polled(input, input.len(), poller, out)?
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
            }

            if search.minimum > input.len() - candidate {
                return Ok(None);
            }
            if let Some(end) = self.match_at_polled(input, candidate, poller, out)? {
                return Ok(Some(candidate..end));
            }
            if candidate == input.len() {
                return Ok(None);
            }
            candidate += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile;
    use crate::executor::ScratchCache;
    use alloc::vec::Vec;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn run_reference(
        pattern: &str,
        flags: &str,
        input: &str,
        start: usize,
    ) -> Option<Vec<Option<Range<usize>>>> {
        let mut compiled = compile(&utf16(pattern), &utf16(flags)).expect("compile");
        // Reference: execute_utf16 / execute_with_interrupt via stripped fast/dfa/onepass
        // Use public execute on UTF-16 (which bypasses Latin-1 OnePassDfa & Latin1Dfa)
        let scratch = ScratchCache::new();
        let m = crate::execute(&scratch, &compiled, &utf16(input), start).expect("exec");
        let _ = &mut compiled;
        let n = usize::from(compiled.capture_count());
        m.map(|m| (0..n).map(|i| m.capture(i).cloned()).collect())
    }

    fn run_latin1_mut(
        pattern: &str,
        flags: &str,
        input: &str,
        start: usize,
    ) -> Option<Vec<Option<Range<usize>>>> {
        let compiled = compile(&utf16(pattern), &utf16(flags)).expect("compile");
        let mut scratch = ScratchCache::new();
        let res = scratch
            .exec_latin1_mut(&compiled, input.as_bytes(), start, || false)
            .expect("exec_latin1_mut");
        let out = res.map(|(span0, raw)| {
            let n = usize::from(compiled.capture_count());
            let mut caps = Vec::with_capacity(n);
            caps.push(Some(span0));
            for i in 1..n {
                let s = raw.get(i * 2).copied().flatten();
                let e = raw.get(i * 2 + 1).copied().flatten();
                caps.push(s.zip(e).map(|(a, b)| a..b));
            }
            caps
        });
        scratch.trim_if_oversized();
        out
    }

    #[test]
    fn onepass_dfa_and_assertions_match_reference() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                r"(\d*)(\D*)",
                "",
                &["", "123", "abc", "123abc", "abc123", "0a9"],
            ),
            (r"(\d*)(\D*)", "g", &["", "123abc456def", "abc"]),
            (
                r"(-[a-z])",
                "i",
                &["", "foo-bar", "FOO-BAR", "abc-", "-Z-a"],
            ),
            (
                r"(^|\s)foo(\s|$)",
                "",
                &[
                    "foo",
                    " foo ",
                    "xfoo",
                    "foox",
                    "a foo",
                    "foo b",
                    "a\tfoo\nb",
                ],
            ),
            (r"^\s*|\s*$", "g", &["", "  hello  ", "hello", "   "]),
            (
                r"^(\d{4})-(\d{2})-(\d{2})$",
                "",
                &["2026-12-28", "2026-12-28x", "x2026-12-28", ""],
            ),
            (
                r"(\w+)=([^;&\s]+)",
                "g",
                &["a=1;b=two&c=3", "noval", "=x", "k=v"],
            ),
            (r"((a)(b))?", "", &["", "ab", "ac", "ba", "x"]),
            (r"(a*)?", "", &["", "aaa", "b"]),
            (r"a(($)|())", "", &["a", "ab", "ba"]),
            (r"(a|b)c", "", &["ac", "bc", "cc", "xbc"]),
            (
                r"\bword\b",
                "",
                &["word", "a word b", "aword", "wordb", "a-word-b", ""],
            ),
            (
                r"\bword\b",
                "i",
                &["WORD", "myWORD", "my WORD!", "word_2", "word-2"],
            ),
            (r"\bword", "", &["word", "wording", "sword", "s word"]),
            (r"word\b", "", &["word", "sword", "wording", "word!"]),
            (r"\b-\b", "", &["a-b", "---", " - ", "-"]),
            (r"^a|b$", "", &["a", "b", "xa", "xb", "ab", "x"]),
            // SWAR cross-lane borrow edge cases (adjacent `first ^ 1` byte after `first`)
            (r"77", "g", &["6776767677.006771", "676767676767677."]),
            (r"aa", "gi", &["bababababababaa.", "BABABABABABABAA."]),
        ];

        for &(pat, flg, inputs) in cases {
            let compiled = compile(&utf16(pat), &utf16(flg)).expect("compile");
            let mut scratch = ScratchCache::new();
            for &inp in inputs {
                for start in 0..=inp.len() {
                    let expected = run_reference(pat, flg, inp, start);
                    let got = run_latin1_mut(pat, flg, inp, start);
                    assert_eq!(
                        got, expected,
                        "exec mismatch for /{pat}/{flg} on {inp:?} @ {start}"
                    );
                    let exp_span = expected.as_ref().and_then(|c| c[0].clone());
                    let got_span = scratch
                        .find_latin1_mut(&compiled, inp.as_bytes(), start, || false)
                        .expect("find_latin1_mut");
                    assert_eq!(
                        got_span, exp_span,
                        "find mismatch for /{pat}/{flg} on {inp:?} @ {start}"
                    );
                }
            }
        }
    }

    #[test]
    fn onepass_compiles_for_unambiguous_patterns() {
        for (pat, flg) in [
            (r"(\d*)(\D*)", ""),
            (r"(-[a-z])", "i"),
            (r"(^|\s)foo(\s|$)", ""),
            (r"^(\d{4})-(\d{2})-(\d{2})$", ""),
            (r"(\w+)=([^;&\s]+)", "g"),
        ] {
            let compiled = compile(&utf16(pat), &utf16(flg)).expect("compile");
            assert!(
                compiled.onepass().is_some(),
                "expected OnePassDfa for /{pat}/{flg}"
            );
        }
        // Ambiguous patterns must cleanly decline OnePassDfa.
        for (pat, flg) in [(r"(a)?a", ""), (r"(a)+", ""), (r"(a+?)(a+)", "")] {
            let compiled = compile(&utf16(pat), &utf16(flg)).expect("compile");
            assert!(
                compiled.onepass().is_none(),
                "expected NO OnePassDfa for /{pat}/{flg}"
            );
        }
    }
}
