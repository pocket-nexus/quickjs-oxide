//! Compact 8-byte RegExp bytecode compiler and runtime metadata.
//!
//! Translates the parsed AST directly into a cache-dense flat instruction
//! stream (`FastOp`, 8 bytes each, `Copy`) with:
//! - literal run coalescing (Latin-1, ASCII case-insensitive, UTF-16),
//! - 256-bit Latin-1 bitmaps for single-character classes and fused repeats,
//! - fused repeats for all single-character atoms (classes, `\s`/`\S`, `.`,
//!   and literals),
//! - conservative auto-possessification when the following continuation is
//!   disjoint from the repeated class or reaches `$` / `Match`,
//! - first-byte dispatch tables for multi-branch alternations preserving exact
//!   left-to-right ECMAScript choice order,
//! - elision of outer capture-0 save/end instructions.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::compiler::search::{
    FirstFast, FirstSet, atom_first_min, sequence_first_min, term_first_min,
};
use crate::compiler::{
    Atom, CharacterClass, Expression, ModifierState, Quantifier, Sequence, Term,
    latin1_class_bitmap, space_ranges,
};
use crate::flags::RegExpFlags;
use crate::opcode::CharacterRange;

pub(crate) const OP_CHAR: u8 = 0;
pub(crate) const OP_LITERAL_LATIN1: u8 = 1;
pub(crate) const OP_LITERAL_ASCII_I: u8 = 2;
pub(crate) const OP_LITERAL_UTF16: u8 = 3;
pub(crate) const OP_DOT: u8 = 4;
pub(crate) const OP_ANY: u8 = 5;
pub(crate) const OP_SPACE: u8 = 6;
pub(crate) const OP_BITMAP: u8 = 7;
pub(crate) const OP_RANGE: u8 = 8;
pub(crate) const OP_CLASS_REPEAT: u8 = 9;
pub(crate) const OP_BYTE_DISPATCH: u8 = 10;
pub(crate) const OP_LINE_START: u8 = 11;
pub(crate) const OP_LINE_END: u8 = 12;
pub(crate) const OP_WORD_BOUNDARY: u8 = 13;
pub(crate) const OP_PREV: u8 = 14;
pub(crate) const OP_BACKREF: u8 = 15;
pub(crate) const OP_LOOKAHEAD: u8 = 16;
pub(crate) const OP_LOOKAHEAD_END: u8 = 17;
pub(crate) const OP_JUMP: u8 = 18;
pub(crate) const OP_SPLIT_NEXT: u8 = 19;
pub(crate) const OP_SPLIT_JUMP: u8 = 20;
pub(crate) const OP_SPLIT: u8 = 21;
pub(crate) const OP_MATCH: u8 = 22;
pub(crate) const OP_SAVE_START: u8 = 23;
pub(crate) const OP_SAVE_END: u8 = 24;
pub(crate) const OP_RESET_CAPTURES: u8 = 25;
pub(crate) const OP_SET_REGISTER: u8 = 26;
pub(crate) const OP_LOOP: u8 = 27;
pub(crate) const OP_SAVE_POSITION: u8 = 28;
pub(crate) const OP_CHECK_ADVANCE: u8 = 29;
pub(crate) const OP_JUMP_IF_NOT_BYTE: u8 = 30;
pub(crate) const OP_JUMP_IF_NOT_BITMAP: u8 = 31;
pub(crate) const OP_CAPTURE_CLASS_REPEAT: u8 = 32;

/// One compact 8-byte instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct FastOp {
    pub op: u8,
    pub a: u8,
    pub b: u16,
    pub c: u32,
}

const _: () = assert!(size_of::<FastOp>() == 8);

impl FastOp {
    #[inline(always)]
    const fn new(op: u8, a: u8, b: u16, c: u32) -> Self {
        Self { op, a, b, c }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FastRange {
    pub latin1: [u64; 4],
    pub ranges: Box<[CharacterRange]>,
    pub inverted: bool,
    pub ignore_case: bool,
}

impl FastRange {
    fn owned_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.ranges)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FollowStop {
    /// No stop hint.
    None,
    /// Continuation unconditionally matches (`FollowInfo::AtMatch`).
    AtMatch,
    /// Continuation requires a character in `set` (or EOF when `allow_eof` is true).
    MustMatch {
        set: FirstSet,
        fast: FirstFast,
        allow_eof: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FastClassRepeat {
    pub latin1: [u64; 4],
    /// `Some(val)` when every character `>= 256` has the same membership `val`.
    pub non_latin1_uniform: Option<bool>,
    pub ranges: Box<[CharacterRange]>,
    pub inverted: bool,
    pub ignore_case: bool,
    pub minimum: u32,
    pub maximum: Option<u32>,
    pub greedy: bool,
    pub possessive: bool,
    pub single_byte: Option<u8>,
    pub follow_stop: FollowStop,
}

impl FastClassRepeat {
    pub(crate) fn owned_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.ranges)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ByteDispatch {
    pub ascii: Box<[u16; 128]>,
    pub non_ascii: u32,
}

impl ByteDispatch {
    fn owned_bytes(&self) -> usize {
        size_of::<[u16; 128]>()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FastProgram {
    pub ops: Box<[FastOp]>,
    pub lit_bytes: Box<[u8]>,
    pub lit_units: Box<[u16]>,
    pub bitmaps: Box<[[u64; 4]]>,
    pub ranges: Box<[FastRange]>,
    pub repeats: Box<[FastClassRepeat]>,
    pub dispatches: Box<[ByteDispatch]>,
    pub backrefs: Box<[Box<[u8]>]>,
    pub has_backref: bool,
}

impl FastProgram {
    pub(crate) fn owned_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.ops)
            + core::mem::size_of_val(&*self.lit_bytes)
            + core::mem::size_of_val(&*self.lit_units)
            + core::mem::size_of_val(&*self.bitmaps)
            + core::mem::size_of_val(&*self.ranges)
            + self
                .ranges
                .iter()
                .map(FastRange::owned_bytes)
                .sum::<usize>()
            + core::mem::size_of_val(&*self.repeats)
            + self
                .repeats
                .iter()
                .map(FastClassRepeat::owned_bytes)
                .sum::<usize>()
            + core::mem::size_of_val(&*self.dispatches)
            + self
                .dispatches
                .iter()
                .map(ByteDispatch::owned_bytes)
                .sum::<usize>()
            + core::mem::size_of_val(&*self.backrefs)
            + self
                .backrefs
                .iter()
                .map(|b| core::mem::size_of_val(&**b))
                .sum::<usize>()
    }
}

/// Conservative knowledge about what must immediately follow a term.
#[derive(Clone, Copy, Debug)]
enum FollowInfo {
    /// Only `SaveEnd`s and `Match` follow; greedy match immediately succeeds.
    AtMatch,
    /// Any successful match of the continuation must start with a character in
    /// `set` (or reach end-of-input when `allow_eof` is true, e.g. `$`).
    MustMatch { set: FirstSet, allow_eof: bool },
    /// Unknown or unrestricted continuation.
    Unknown,
}

fn non_latin1_uniform_for(
    ranges: &[CharacterRange],
    inverted: bool,
    ignore_case: bool,
    max_code_point: u32,
) -> Option<bool> {
    if ignore_case {
        // Non-Latin-1 code points (U+212A, U+017F, U+0178, U+039C, U+03BC) can
        // fold into Latin-1 under ignore_case. Keep UTF-16 exact via ranges.
        return None;
    }
    if ranges.is_empty() || ranges.last().is_some_and(|r| r.end < 256) {
        return Some(inverted);
    }
    if ranges.len() == 1 && ranges[0].start <= 256 && ranges[0].end >= max_code_point {
        return Some(!inverted);
    }
    None
}

fn single_byte_of(latin1: &[u64; 4], non_latin1_uniform: Option<bool>) -> Option<u8> {
    if non_latin1_uniform != Some(false) {
        return None;
    }
    let count = latin1[0].count_ones()
        + latin1[1].count_ones()
        + latin1[2].count_ones()
        + latin1[3].count_ones();
    if count != 1 {
        return None;
    }
    for (idx, &w) in latin1.iter().enumerate() {
        if w != 0 {
            return Some((idx as u32 * 64 + w.trailing_zeros()) as u8);
        }
    }
    None
}

/// Build a `FastClassRepeat` for any eligible forward single-character atom.
pub(crate) fn build_class_repeat(
    atom: &Atom,
    quantifier: Quantifier,
    modifiers: ModifierState,
    unicode: bool,
    possessive: bool,
) -> Option<FastClassRepeat> {
    let max_cp = if unicode { 0x10_ffff } else { 0xffff };
    match atom {
        Atom::Class(class) if class.strings.is_empty() => {
            let latin1 = latin1_class_bitmap(
                &class.ranges,
                class.inverted,
                modifiers.ignore_case,
                unicode,
            );
            let non_latin1_uniform = non_latin1_uniform_for(
                &class.ranges,
                class.inverted,
                modifiers.ignore_case,
                max_cp,
            );
            let single_byte = single_byte_of(&latin1, non_latin1_uniform);
            let ranges = if non_latin1_uniform.is_some() {
                Box::new([])
            } else {
                class.ranges.clone().into_boxed_slice()
            };
            Some(FastClassRepeat {
                latin1,
                non_latin1_uniform,
                ranges,
                inverted: class.inverted,
                ignore_case: modifiers.ignore_case,
                minimum: quantifier.minimum,
                maximum: quantifier.maximum,
                greedy: quantifier.greedy,
                possessive: quantifier.greedy && possessive,
                single_byte,
                follow_stop: FollowStop::None,
            })
        }
        Atom::Space { inverted } => {
            let set = FirstSet::space(*inverted);
            let ranges = space_ranges().into_boxed_slice();
            Some(FastClassRepeat {
                latin1: set.latin1,
                non_latin1_uniform: None,
                ranges,
                inverted: *inverted,
                ignore_case: false,
                minimum: quantifier.minimum,
                maximum: quantifier.maximum,
                greedy: quantifier.greedy,
                possessive: quantifier.greedy && possessive,
                single_byte: None,
                follow_stop: FollowStop::None,
            })
        }
        Atom::Dot => {
            if modifiers.dot_all {
                Some(FastClassRepeat {
                    latin1: [u64::MAX; 4],
                    non_latin1_uniform: Some(true),
                    ranges: Box::new([]),
                    inverted: true,
                    ignore_case: false,
                    minimum: quantifier.minimum,
                    maximum: quantifier.maximum,
                    greedy: quantifier.greedy,
                    possessive: quantifier.greedy && possessive,
                    single_byte: None,
                    follow_stop: FollowStop::None,
                })
            } else {
                let mut latin1 = [u64::MAX; 4];
                latin1[0] &= !((1u64 << 0x0a) | (1u64 << 0x0d));
                let ranges = vec![
                    CharacterRange::new(0x000a, 0x000a),
                    CharacterRange::new(0x000d, 0x000d),
                    CharacterRange::new(0x2028, 0x2029),
                ]
                .into_boxed_slice();
                Some(FastClassRepeat {
                    latin1,
                    non_latin1_uniform: None,
                    ranges,
                    inverted: true,
                    ignore_case: false,
                    minimum: quantifier.minimum,
                    maximum: quantifier.maximum,
                    greedy: quantifier.greedy,
                    possessive: quantifier.greedy && possessive,
                    single_byte: None,
                    follow_stop: FollowStop::None,
                })
            }
        }
        Atom::Literal(value) => {
            let value = if modifiers.ignore_case {
                crate::unicode::case::regexp_canonicalize(*value, unicode)
            } else {
                *value
            };
            let range = [CharacterRange::new(value, value)];
            let latin1 = latin1_class_bitmap(&range, false, modifiers.ignore_case, unicode);
            let non_latin1_uniform =
                non_latin1_uniform_for(&range, false, modifiers.ignore_case, max_cp);
            let single_byte = single_byte_of(&latin1, non_latin1_uniform);
            let ranges: Box<[CharacterRange]> = if non_latin1_uniform.is_some() {
                Box::new([])
            } else {
                Box::new(range)
            };
            Some(FastClassRepeat {
                latin1,
                non_latin1_uniform,
                ranges,
                inverted: false,
                ignore_case: modifiers.ignore_case,
                minimum: quantifier.minimum,
                maximum: quantifier.maximum,
                greedy: quantifier.greedy,
                possessive: quantifier.greedy && possessive,
                single_byte,
                follow_stop: FollowStop::None,
            })
        }
        _ => None,
    }
}

fn repeat_first_set(rep: &FastClassRepeat) -> FirstSet {
    FirstSet {
        latin1: rep.latin1,
        non_latin1: rep.non_latin1_uniform != Some(false),
    }
}

fn is_possessive_for(rep: &FastClassRepeat, follow: FollowInfo) -> bool {
    if !rep.greedy {
        return false;
    }
    match follow {
        FollowInfo::AtMatch => true,
        FollowInfo::MustMatch { set, .. } => repeat_first_set(rep).is_disjoint_from(&set),
        FollowInfo::Unknown => false,
    }
}

fn follow_stop_for(follow: FollowInfo) -> FollowStop {
    match follow {
        FollowInfo::AtMatch => FollowStop::AtMatch,
        FollowInfo::MustMatch { set, allow_eof } => {
            let fast = set.classify_latin1();
            if matches!(fast, FirstFast::Any) && set.non_latin1 {
                FollowStop::None
            } else {
                FollowStop::MustMatch {
                    set,
                    fast,
                    allow_eof,
                }
            }
        }
        FollowInfo::Unknown => FollowStop::None,
    }
}

struct FastBuilder {
    ops: Vec<FastOp>,
    lit_bytes: Vec<u8>,
    lit_units: Vec<u16>,
    bitmaps: Vec<[u64; 4]>,
    ranges: Vec<FastRange>,
    repeats: Vec<FastClassRepeat>,
    dispatches: Vec<ByteDispatch>,
    backrefs: Vec<Box<[u8]>>,
    register_depth: u16,
    max_registers: u16,
    modifiers: ModifierState,
    unicode: bool,
    has_backref: bool,
    overflowed: bool,
}

impl FastBuilder {
    fn new(flags: RegExpFlags) -> Self {
        Self {
            ops: Vec::new(),
            lit_bytes: Vec::new(),
            lit_units: Vec::new(),
            bitmaps: Vec::new(),
            ranges: Vec::new(),
            repeats: Vec::new(),
            dispatches: Vec::new(),
            backrefs: Vec::new(),
            register_depth: 0,
            max_registers: 0,
            modifiers: ModifierState::from_flags(flags),
            unicode: flags.is_unicode(),
            has_backref: false,
            overflowed: false,
        }
    }

    pub(crate) fn compile(expression: &Expression, flags: RegExpFlags) -> Option<FastProgram> {
        let mut builder = Self::new(flags);
        builder.compile_expression(expression, false, FollowInfo::AtMatch);
        builder.emit(FastOp::new(OP_MATCH, 0, 0, 0));
        if builder.overflowed || builder.max_registers > u16::from(u8::MAX) {
            return None;
        }
        Some(FastProgram {
            ops: builder.ops.into_boxed_slice(),
            lit_bytes: builder.lit_bytes.into_boxed_slice(),
            lit_units: builder.lit_units.into_boxed_slice(),
            bitmaps: builder.bitmaps.into_boxed_slice(),
            ranges: builder.ranges.into_boxed_slice(),
            repeats: builder.repeats.into_boxed_slice(),
            dispatches: builder.dispatches.into_boxed_slice(),
            backrefs: builder.backrefs.into_boxed_slice(),
            has_backref: builder.has_backref,
        })
    }

    fn emit(&mut self, op: FastOp) -> usize {
        let idx = self.ops.len();
        self.ops.push(op);
        idx
    }

    fn patch_jump(&mut self, index: usize, target: usize) {
        if let Ok(target) = u32::try_from(target) {
            self.ops[index] = FastOp::new(OP_JUMP, 0, 0, target);
        } else {
            self.overflowed = true;
        }
    }

    fn patch_split(&mut self, index: usize, first: usize, second: usize) {
        let Ok(first_u32) = u32::try_from(first) else {
            self.overflowed = true;
            return;
        };
        let Ok(second_u32) = u32::try_from(second) else {
            self.overflowed = true;
            return;
        };
        if first == index + 1 {
            self.ops[index] = FastOp::new(OP_SPLIT_NEXT, 0, 0, second_u32);
        } else if second == index + 1 {
            self.ops[index] = FastOp::new(OP_SPLIT_JUMP, 0, 0, first_u32);
        } else if let Ok(first_u16) = u16::try_from(first) {
            self.ops[index] = FastOp::new(OP_SPLIT, 0, first_u16, second_u32);
        } else {
            self.overflowed = true;
        }
    }

    fn patch_preferred_split(&mut self, index: usize, body: usize, after: usize, greedy: bool) {
        if greedy {
            self.patch_split(index, body, after);
        } else {
            self.patch_split(index, after, body);
        }
    }

    fn allocate_register(&mut self) -> u8 {
        if self.register_depth >= u16::from(u8::MAX) {
            self.overflowed = true;
            return 0;
        }
        let reg = self.register_depth as u8;
        self.register_depth += 1;
        self.max_registers = self.max_registers.max(self.register_depth);
        reg
    }

    fn release_register(&mut self, reg: u8) {
        if !self.overflowed {
            debug_assert_eq!(self.register_depth, u16::from(reg) + 1);
            self.register_depth -= 1;
        }
    }

    fn compile_expression(&mut self, expression: &Expression, backward: bool, follow: FollowInfo) {
        if !backward
            && expression.alternatives.len() >= 3
            && self.try_compile_byte_dispatch(expression, follow)
        {
            return;
        }
        self.compile_alternatives(
            &expression.alternatives,
            (0..expression.alternatives.len())
                .collect::<Vec<_>>()
                .as_slice(),
            backward,
            follow,
        );
    }

    fn emit_first_guard(&mut self, first: FirstSet) -> Option<(usize, u8, u8, u16)> {
        match first.classify_latin1() {
            FirstFast::SingleByte(b) if !first.non_latin1 => {
                let idx = self.emit(FastOp::new(OP_JUMP_IF_NOT_BYTE, b, 0, u32::MAX));
                Some((idx, OP_JUMP_IF_NOT_BYTE, b, 0))
            }
            FirstFast::SingleByte(_)
            | FirstFast::TwoBytes(_, _)
            | FirstFast::ThreeBytes(_, _, _)
            | FirstFast::Range(_, _)
            | FirstFast::Bitmap => {
                let bm_idx = u16::try_from(self.bitmaps.len()).ok()?;
                self.bitmaps.push(first.latin1);
                let non_l1 = u8::from(first.non_latin1);
                let idx = self.emit(FastOp::new(OP_JUMP_IF_NOT_BITMAP, non_l1, bm_idx, u32::MAX));
                Some((idx, OP_JUMP_IF_NOT_BITMAP, non_l1, bm_idx))
            }
            FirstFast::Any | FirstFast::None => None,
        }
    }

    fn patch_guard(&mut self, guard: (usize, u8, u8, u16), target: usize) {
        let (idx, op, a, b) = guard;
        if let Ok(target_u32) = u32::try_from(target) {
            self.ops[idx] = FastOp::new(op, a, b, target_u32);
        } else {
            self.overflowed = true;
        }
    }

    fn compile_alternatives(
        &mut self,
        all_alternatives: &[Sequence],
        indices: &[usize],
        backward: bool,
        follow: FollowInfo,
    ) {
        let branch_info: Vec<(usize, FirstSet)> = if !backward && indices.len() >= 2 {
            indices
                .iter()
                .map(|&alt_idx| {
                    sequence_first_min(&all_alternatives[alt_idx], self.modifiers, self.unicode)
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut end_jumps = Vec::new();
        for (pos, &alt_idx) in indices.iter().enumerate() {
            let sequence = &all_alternatives[alt_idx];
            if pos + 1 == indices.len() {
                self.compile_sequence(sequence, backward, follow);
                break;
            }
            let mut guard = None;
            let mut disjoint_from_rest = false;
            if !branch_info.is_empty() {
                let (min_len, first) = branch_info[pos];
                if min_len > 0 {
                    guard = self.emit_first_guard(first);
                    if guard.is_some() {
                        let mut rest_all_nonempty = true;
                        let mut rest_first = FirstSet::empty();
                        for &(r_min, r_first) in &branch_info[pos + 1..] {
                            if r_min == 0 {
                                rest_all_nonempty = false;
                                break;
                            }
                            rest_first.union(&r_first);
                        }
                        if rest_all_nonempty && first.is_disjoint_from(&rest_first) {
                            disjoint_from_rest = true;
                        }
                    }
                }
            }
            let split = if disjoint_from_rest {
                None
            } else {
                Some(self.emit(FastOp::new(OP_SPLIT_NEXT, 0, 0, u32::MAX)))
            };
            let first_pc = self.ops.len();
            self.compile_sequence(sequence, backward, follow);
            let jump = self.emit(FastOp::new(OP_JUMP, 0, 0, u32::MAX));
            let second_pc = self.ops.len();
            if let Some(split_idx) = split {
                self.patch_split(split_idx, first_pc, second_pc);
            }
            if let Some(g) = guard {
                self.patch_guard(g, second_pc);
            }
            end_jumps.push(jump);
        }
        let end = self.ops.len();
        for jump in end_jumps {
            self.patch_jump(jump, end);
        }
    }

    /// Emit an O(1) ASCII first-byte dispatch table when a multi-branch
    /// disjunction has narrow per-branch first sets without blowing up code size.
    fn try_compile_byte_dispatch(&mut self, expression: &Expression, follow: FollowInfo) -> bool {
        let alts = &expression.alternatives;
        let mut alt_firsts = Vec::with_capacity(alts.len());
        for seq in alts {
            let (min_len, first) = sequence_first_min(seq, self.modifiers, self.unicode);
            if min_len == 0 {
                return false;
            }
            alt_firsts.push(first);
        }

        let mut byte_buckets: [Vec<usize>; 128] = core::array::from_fn(|_| Vec::new());
        let mut non_ascii_bucket = Vec::new();
        for (idx, first) in alt_firsts.iter().enumerate() {
            for b in 0u8..128u8 {
                if first.contains_byte(b) {
                    byte_buckets[b as usize].push(idx);
                }
            }
            if first.non_latin1 || first.latin1[2] != 0 || first.latin1[3] != 0 {
                non_ascii_bucket.push(idx);
            }
        }

        // Deduplicate non-empty buckets so ranges like `[a-z]` share one code block.
        let mut distinct: Vec<Vec<usize>> = Vec::new();
        let mut byte_to_bucket = [usize::MAX; 128];
        for b in 0..128 {
            if byte_buckets[b].is_empty() {
                continue;
            }
            let id = if let Some(pos) = distinct.iter().position(|d| *d == byte_buckets[b]) {
                pos
            } else {
                distinct.push(byte_buckets[b].clone());
                distinct.len() - 1
            };
            byte_to_bucket[b] = id;
        }
        let non_ascii_id = if non_ascii_bucket.is_empty() {
            usize::MAX
        } else if let Some(pos) = distinct.iter().position(|d| *d == non_ascii_bucket) {
            pos
        } else {
            distinct.push(non_ascii_bucket);
            distinct.len() - 1
        };

        if distinct.is_empty() {
            return false;
        }
        let total_instances: usize = distinct.iter().map(Vec::len).sum();
        let max_bucket = distinct.iter().map(Vec::len).max().unwrap_or(0);
        // Must meaningfully shrink dispatch fanout and stay within 2x code budget.
        if max_bucket >= alts.len() || total_instances > alts.len().saturating_mul(2) {
            return false;
        }
        // Check table capacity & PC range conservatively.
        if self.dispatches.len() >= usize::from(u16::MAX)
            || self.ops.len() + total_instances * 16 >= usize::from(u16::MAX)
        {
            return false;
        }

        let dispatch_idx = self.dispatches.len() as u16;
        self.dispatches.push(ByteDispatch {
            ascii: Box::new([u16::MAX; 128]),
            non_ascii: u32::MAX,
        });
        self.emit(FastOp::new(OP_BYTE_DISPATCH, 0, dispatch_idx, 0));

        let mut bucket_pcs = Vec::with_capacity(distinct.len());
        let mut end_jumps = Vec::with_capacity(distinct.len());
        for (i, bucket) in distinct.iter().enumerate() {
            let pc = self.ops.len();
            bucket_pcs.push(pc);
            self.compile_alternatives(alts, bucket, false, follow);
            if i + 1 < distinct.len() {
                let jump = self.emit(FastOp::new(OP_JUMP, 0, 0, u32::MAX));
                end_jumps.push(jump);
            }
        }
        let end = self.ops.len();
        for jump in end_jumps {
            self.patch_jump(jump, end);
        }

        // Fill table; if any ASCII target exceeds u16::MAX, mark overflowed so
        // compile falls back cleanly.
        let table = &mut self.dispatches[dispatch_idx as usize];
        for (slot, &id) in table.ascii.iter_mut().zip(&byte_to_bucket) {
            if id != usize::MAX {
                if let Ok(pc_u16) = u16::try_from(bucket_pcs[id]) {
                    *slot = pc_u16;
                } else {
                    self.overflowed = true;
                }
            }
        }
        if non_ascii_id != usize::MAX {
            if let Ok(pc_u32) = u32::try_from(bucket_pcs[non_ascii_id]) {
                table.non_ascii = pc_u32;
            } else {
                self.overflowed = true;
            }
        }
        true
    }

    fn compute_sequence_follows(&self, sequence: &Sequence, outer: FollowInfo) -> Vec<FollowInfo> {
        let len = sequence.len();
        let mut follows = vec![FollowInfo::Unknown; len];
        if len == 0 {
            return follows;
        }
        follows[len - 1] = outer;
        for i in (0..len - 1).rev() {
            let next = &sequence[i + 1];
            let next_follow = follows[i + 1];
            follows[i] = self.term_follow_for_predecessor(next, next_follow);
        }
        follows
    }

    fn term_follow_for_predecessor(&self, next: &Term, after_next: FollowInfo) -> FollowInfo {
        if next.quantifier.is_none() {
            match &next.atom {
                Atom::LineEnd if !self.modifiers.multiline => {
                    return FollowInfo::MustMatch {
                        set: FirstSet::empty(),
                        allow_eof: true,
                    };
                }
                Atom::LineEnd if self.modifiers.multiline => {
                    let mut set = FirstSet::empty();
                    set.latin1[0] = (1u64 << 0x0a) | (1u64 << 0x0d);
                    set.non_latin1 = true; // U+2028, U+2029
                    return FollowInfo::MustMatch {
                        set,
                        allow_eof: true,
                    };
                }
                _ => {}
            }
        }
        let (min_len, first) = term_first_min(next, self.modifiers, self.unicode);
        if min_len > 0 {
            return FollowInfo::MustMatch {
                set: first,
                allow_eof: false,
            };
        }
        // If `next` has `minimum == 0`, its 0-iteration branch unconditionally
        // skips it, so if `after_next` already reaches `Match`, the continuation
        // can never fail and backtrack into the predecessor.
        if next.quantifier.is_some_and(|q| q.minimum == 0)
            && matches!(after_next, FollowInfo::AtMatch)
        {
            return FollowInfo::AtMatch;
        }
        // Optional term (`minimum == 0`): may match its first set OR skip to `after_next`.
        if let FollowInfo::MustMatch { mut set, allow_eof } = after_next {
            set.union(&first);
            return FollowInfo::MustMatch { set, allow_eof };
        }
        FollowInfo::Unknown
    }

    fn compile_sequence(&mut self, sequence: &Sequence, backward: bool, follow: FollowInfo) {
        if backward {
            for term in sequence.iter().rev() {
                self.compile_term(term, true, FollowInfo::Unknown);
            }
            return;
        }
        let follows = self.compute_sequence_follows(sequence, follow);
        let mut idx = 0;
        while idx < sequence.len() {
            if let Some(consumed) = self.try_emit_literal_run(&sequence[idx..]) {
                idx += consumed;
                continue;
            }
            self.compile_term(&sequence[idx], false, follows[idx]);
            idx += 1;
        }
    }

    fn try_emit_literal_run(&mut self, rest: &[Term]) -> Option<usize> {
        if self.modifiers.ignore_case {
            // Coalesce consecutive unquantified ASCII literals under ignore_case.
            let mut bytes = Vec::new();
            let mut consumed = 0;
            for term in rest {
                if term.quantifier.is_some() {
                    break;
                }
                let Atom::Literal(cp) = term.atom else {
                    break;
                };
                if cp >= 128 {
                    break;
                }
                bytes.push((cp as u8).to_ascii_lowercase());
                consumed += 1;
                if bytes.len() >= usize::from(u16::MAX) {
                    break;
                }
            }
            if consumed < 2 {
                return None;
            }
            let Ok(off) = u32::try_from(self.lit_bytes.len()) else {
                self.overflowed = true;
                return Some(consumed);
            };
            let has_ks = self.unicode && bytes.iter().any(|&b| b == b'k' || b == b's');
            let len = bytes.len() as u16;
            self.lit_bytes.extend_from_slice(&bytes);
            self.emit(FastOp::new(OP_LITERAL_ASCII_I, u8::from(has_ks), len, off));
            return Some(consumed);
        }

        // Case-sensitive literal run.
        let mut units = Vec::new();
        let mut all_latin1 = true;
        let mut consumed = 0;
        for term in rest {
            if term.quantifier.is_some() {
                break;
            }
            let Atom::Literal(cp) = term.atom else {
                break;
            };
            // In Unicode mode, a lone surrogate must not match the first half of
            // a valid surrogate pair in the input.
            if self.unicode && (0xd800..=0xdfff).contains(&cp) {
                break;
            }
            let add_len = if cp > 0xffff { 2 } else { 1 };
            if units.len() + add_len > usize::from(u16::MAX) {
                break;
            }
            if cp > 0xffff {
                all_latin1 = false;
                units.push(((cp - 0x10000) / 1024 + 0xd800) as u16);
                units.push(((cp - 0x10000) % 1024 + 0xdc00) as u16);
            } else {
                if cp > 0xff {
                    all_latin1 = false;
                }
                units.push(cp as u16);
            }
            consumed += 1;
        }
        if consumed < 2 {
            return None;
        }
        if all_latin1 {
            let Ok(off) = u32::try_from(self.lit_bytes.len()) else {
                self.overflowed = true;
                return Some(consumed);
            };
            let len = units.len() as u16;
            self.lit_bytes.extend(units.iter().map(|&u| u as u8));
            self.emit(FastOp::new(OP_LITERAL_LATIN1, 0, len, off));
        } else {
            let Ok(off) = u32::try_from(self.lit_units.len()) else {
                self.overflowed = true;
                return Some(consumed);
            };
            let len = units.len() as u16;
            self.lit_units.extend_from_slice(&units);
            self.emit(FastOp::new(OP_LITERAL_UTF16, 0, len, off));
        }
        Some(consumed)
    }

    fn compile_term(&mut self, term: &Term, backward: bool, follow: FollowInfo) {
        match term.quantifier {
            Some(quantifier) => self.compile_quantified(&term.atom, quantifier, backward, follow),
            None => self.compile_atom(&term.atom, backward, follow),
        }
    }

    fn compile_atom(&mut self, atom: &Atom, backward: bool, follow: FollowInfo) {
        match atom {
            Atom::Literal(value) => {
                let value = if self.modifiers.ignore_case {
                    crate::unicode::case::regexp_canonicalize(*value, self.unicode)
                } else {
                    *value
                };
                self.emit_backward_guard(backward);
                self.emit(FastOp::new(
                    OP_CHAR,
                    u8::from(self.modifiers.ignore_case),
                    0,
                    value,
                ));
                self.emit_backward_guard(backward);
            }
            Atom::Dot => {
                self.emit_backward_guard(backward);
                self.emit(FastOp::new(
                    if self.modifiers.dot_all {
                        OP_ANY
                    } else {
                        OP_DOT
                    },
                    0,
                    0,
                    0,
                ));
                self.emit_backward_guard(backward);
            }
            Atom::LineStart => {
                self.emit(FastOp::new(
                    OP_LINE_START,
                    u8::from(self.modifiers.multiline),
                    0,
                    0,
                ));
            }
            Atom::LineEnd => {
                self.emit(FastOp::new(
                    OP_LINE_END,
                    u8::from(self.modifiers.multiline),
                    0,
                    0,
                ));
            }
            Atom::WordBoundary { inverted } => {
                let flags = u8::from(*inverted) | (u8::from(self.modifiers.ignore_case) << 1);
                self.emit(FastOp::new(OP_WORD_BOUNDARY, flags, 0, 0));
            }
            Atom::Space { inverted } => {
                self.emit_backward_guard(backward);
                self.emit(FastOp::new(OP_SPACE, u8::from(*inverted), 0, 0));
                self.emit_backward_guard(backward);
            }
            Atom::Class(class) => {
                self.compile_character_class(class, backward);
            }
            Atom::BackReference { captures } => {
                self.has_backref = true;
                let Ok(idx) = u16::try_from(self.backrefs.len()) else {
                    self.overflowed = true;
                    return;
                };
                self.backrefs.push(captures.clone());
                let flags = u8::from(self.modifiers.ignore_case) | (u8::from(backward) << 1);
                self.emit(FastOp::new(OP_BACKREF, flags, idx, 0));
            }
            Atom::LookAround {
                negative,
                backward: la_backward,
                expression,
                ..
            } => {
                let start = self.emit(FastOp::new(OP_LOOKAHEAD, u8::from(*negative), 0, u32::MAX));
                self.compile_expression(expression, *la_backward, FollowInfo::Unknown);
                self.emit(FastOp::new(OP_LOOKAHEAD_END, u8::from(*negative), 0, 0));
                if let Ok(target) = u32::try_from(self.ops.len()) {
                    self.ops[start] = FastOp::new(OP_LOOKAHEAD, u8::from(*negative), 0, target);
                } else {
                    self.overflowed = true;
                }
            }
            Atom::Group {
                capture,
                modifiers,
                expression,
            } => {
                let saved = self.modifiers;
                if let Some(modifiers) = modifiers {
                    self.modifiers = *modifiers;
                }
                // Fuse a single capturing group over a possessive forward
                // single-character quantified atom (`(\w+)`, `([^#?]*)`,
                // `(\d*)`, `(.*)`) into one `OP_CAPTURE_CLASS_REPEAT` op.
                if !backward
                    && let Some(capture) = *capture
                    && let [seq] = expression.alternatives.as_slice()
                    && let [term] = seq.as_slice()
                    && let Some(quantifier) = term.quantifier
                    && quantifier.maximum != Some(0)
                    && let Some(mut rep) = build_class_repeat(
                        &term.atom,
                        quantifier,
                        self.modifiers,
                        self.unicode,
                        false,
                    )
                    && is_possessive_for(&rep, follow)
                {
                    rep.possessive = true;
                    rep.follow_stop = FollowStop::None;
                    if let Ok(idx) = u16::try_from(self.repeats.len()) {
                        self.repeats.push(rep);
                        self.emit(FastOp::new(OP_CAPTURE_CLASS_REPEAT, capture, idx, 0));
                    } else {
                        self.overflowed = true;
                    }
                    self.modifiers = saved;
                    return;
                }
                if let Some(capture) = capture {
                    self.emit(FastOp::new(
                        if backward { OP_SAVE_END } else { OP_SAVE_START },
                        *capture,
                        0,
                        0,
                    ));
                }
                self.compile_expression(expression, backward, follow);
                self.modifiers = saved;
                if let Some(capture) = capture {
                    self.emit(FastOp::new(
                        if backward { OP_SAVE_START } else { OP_SAVE_END },
                        *capture,
                        0,
                        0,
                    ));
                }
            }
        }
    }

    fn emit_single_class_range(&mut self, class: &CharacterClass) {
        let max_cp = if self.unicode { 0x10_ffff } else { 0xffff };
        let latin1 = latin1_class_bitmap(
            &class.ranges,
            class.inverted,
            self.modifiers.ignore_case,
            self.unicode,
        );
        if let Some(non_latin1_match) = non_latin1_uniform_for(
            &class.ranges,
            class.inverted,
            self.modifiers.ignore_case,
            max_cp,
        ) {
            let Ok(idx) = u16::try_from(self.bitmaps.len()) else {
                self.overflowed = true;
                return;
            };
            self.bitmaps.push(latin1);
            self.emit(FastOp::new(OP_BITMAP, u8::from(non_latin1_match), idx, 0));
        } else {
            let Ok(idx) = u16::try_from(self.ranges.len()) else {
                self.overflowed = true;
                return;
            };
            self.ranges.push(FastRange {
                latin1,
                ranges: class.ranges.clone().into_boxed_slice(),
                inverted: class.inverted,
                ignore_case: self.modifiers.ignore_case,
            });
            self.emit(FastOp::new(OP_RANGE, 0, idx, 0));
        }
    }

    fn compile_character_class(&mut self, class: &CharacterClass, backward: bool) {
        self.emit_backward_guard(backward);
        let mut strings = class
            .strings
            .iter()
            .filter(|string| !string.is_empty())
            .map(Box::as_ref)
            .collect::<Vec<_>>();
        strings.sort_unstable_by(|left, right| {
            right.len().cmp(&left.len()).then_with(|| left.cmp(right))
        });

        let has_empty_string = class.strings.iter().any(|string| string.is_empty());
        let has_range = class.inverted || !class.ranges.is_empty() || class.strings.is_empty();
        let alternative_count =
            strings.len() + usize::from(has_range) + usize::from(has_empty_string);
        debug_assert!(alternative_count > 0);

        let mut end_jumps = Vec::with_capacity(alternative_count.saturating_sub(1));
        let mut alternative_index = 0;
        for string in strings {
            let split = self.begin_class_alternative(alternative_index, alternative_count);
            for character in string {
                self.emit(FastOp::new(
                    OP_CHAR,
                    u8::from(self.modifiers.ignore_case),
                    0,
                    *character,
                ));
            }
            self.end_class_alternative(split, &mut end_jumps);
            alternative_index += 1;
        }
        if has_range {
            let split = self.begin_class_alternative(alternative_index, alternative_count);
            self.emit_single_class_range(class);
            self.end_class_alternative(split, &mut end_jumps);
            alternative_index += 1;
        }
        if has_empty_string {
            let split = self.begin_class_alternative(alternative_index, alternative_count);
            debug_assert!(split.is_none());
        }
        let end = self.ops.len();
        for jump in end_jumps {
            self.patch_jump(jump, end);
        }
        self.emit_backward_guard(backward);
    }

    fn begin_class_alternative(
        &mut self,
        alternative_index: usize,
        alternative_count: usize,
    ) -> Option<usize> {
        (alternative_index + 1 < alternative_count)
            .then(|| self.emit(FastOp::new(OP_SPLIT_NEXT, 0, 0, u32::MAX)))
    }

    fn end_class_alternative(&mut self, split: Option<usize>, end_jumps: &mut Vec<usize>) {
        let Some(split) = split else {
            return;
        };
        let body = split + 1;
        let jump = self.emit(FastOp::new(OP_JUMP, 0, 0, u32::MAX));
        let next = self.ops.len();
        self.patch_split(split, body, next);
        end_jumps.push(jump);
    }

    fn compile_quantified(
        &mut self,
        atom: &Atom,
        quantifier: Quantifier,
        backward: bool,
        follow: FollowInfo,
    ) {
        let capture_range = atom.capture_range();
        if quantifier.maximum == Some(0) {
            self.emit_capture_reset(capture_range);
            return;
        }

        if !backward
            && let Some(mut rep) =
                build_class_repeat(atom, quantifier, self.modifiers, self.unicode, false)
        {
            rep.possessive = is_possessive_for(&rep, follow);
            rep.follow_stop = if rep.possessive {
                FollowStop::None
            } else {
                follow_stop_for(follow)
            };
            let Ok(idx) = u16::try_from(self.repeats.len()) else {
                self.overflowed = true;
                return;
            };
            self.repeats.push(rep);
            self.emit(FastOp::new(OP_CLASS_REPEAT, 0, idx, 0));
            return;
        }

        self.compile_required_repetitions(atom, quantifier.minimum, capture_range, backward);
        match quantifier.maximum {
            Some(maximum) if maximum == quantifier.minimum => {}
            Some(maximum) => {
                self.compile_optional_repetitions(
                    atom,
                    maximum - quantifier.minimum,
                    quantifier.greedy,
                    capture_range,
                    backward,
                    follow,
                );
            }
            None => {
                self.compile_unbounded_repetition(
                    atom,
                    quantifier.greedy,
                    capture_range,
                    backward,
                    follow,
                );
            }
        }
    }

    fn compile_required_repetitions(
        &mut self,
        atom: &Atom,
        count: u32,
        capture_range: Option<(u8, u8)>,
        backward: bool,
    ) {
        match count {
            0 => self.emit_capture_reset(capture_range),
            1 => self.compile_iteration(atom, capture_range, backward),
            count => {
                let register = self.allocate_register();
                self.emit(FastOp::new(OP_SET_REGISTER, register, 0, count));
                let start = self.ops.len();
                self.compile_iteration(atom, capture_range, backward);
                if let Ok(target) = u32::try_from(start) {
                    self.emit(FastOp::new(OP_LOOP, register, 0, target));
                } else {
                    self.overflowed = true;
                }
                self.release_register(register);
            }
        }
    }

    fn compile_optional_repetitions(
        &mut self,
        atom: &Atom,
        count: u32,
        greedy: bool,
        capture_range: Option<(u8, u8)>,
        backward: bool,
        follow: FollowInfo,
    ) {
        if count == 0 {
            return;
        }
        // For a single greedy optional term (`atom?`), guard entry with its
        // first-character set so misses skip directly to `after` without
        // pushing a Split frame or recording/rolling back captures. When
        // `First(atom)` is also disjoint from `follow`, omit the Split entirely.
        let mut guard_op: Option<(usize, u8, u8, u16)> = None;
        let mut disjoint_from_follow = false;
        if !backward && count == 1 && greedy {
            let (min_len, first) = atom_first_min(atom, self.modifiers, self.unicode);
            if min_len > 0 {
                guard_op = self.emit_first_guard(first);
                if let Some((_, op_code, byte, _)) = guard_op {
                    if let FollowInfo::MustMatch { set, .. } = follow
                        && first.is_disjoint_from(&set)
                    {
                        disjoint_from_follow = true;
                    } else if matches!(follow, FollowInfo::AtMatch)
                        && op_code == OP_JUMP_IF_NOT_BYTE
                        && atom_infallible_after_byte(atom, byte, self.modifiers)
                    {
                        disjoint_from_follow = true;
                    }
                }
            }
        }
        let register = if count > 1 {
            let register = self.allocate_register();
            self.emit(FastOp::new(OP_SET_REGISTER, register, 0, count));
            Some(register)
        } else {
            None
        };
        let decision = if disjoint_from_follow {
            None
        } else {
            Some(self.emit(FastOp::new(OP_SPLIT_NEXT, 0, 0, u32::MAX)))
        };
        let body = self.ops.len();
        let advance_register = if atom.can_match_empty() {
            let register = self.allocate_register();
            self.emit(FastOp::new(OP_SAVE_POSITION, register, 0, 0));
            Some(register)
        } else {
            None
        };
        let body_follow = if !backward && count == 1 && advance_register.is_none() {
            match follow {
                FollowInfo::AtMatch => FollowInfo::AtMatch,
                FollowInfo::MustMatch { .. } if disjoint_from_follow => follow,
                _ => FollowInfo::Unknown,
            }
        } else {
            FollowInfo::Unknown
        };
        self.emit_capture_reset(capture_range);
        self.compile_atom(atom, backward, body_follow);
        if let Some(register) = advance_register {
            self.emit(FastOp::new(OP_CHECK_ADVANCE, register, 0, 0));
        }
        if let Some(register) = register {
            let target_pc = decision.unwrap_or(body);
            if let Ok(target) = u32::try_from(target_pc) {
                self.emit(FastOp::new(OP_LOOP, register, 0, target));
            } else {
                self.overflowed = true;
            }
        }
        let after = self.ops.len();
        if let Some(decision_idx) = decision {
            self.patch_preferred_split(decision_idx, body, after, greedy);
        }
        if let Some(g) = guard_op {
            self.patch_guard(g, after);
        }
        if let Some(register) = advance_register {
            self.release_register(register);
        }
        if let Some(register) = register {
            self.release_register(register);
        }
    }

    fn compile_unbounded_repetition(
        &mut self,
        atom: &Atom,
        greedy: bool,
        capture_range: Option<(u8, u8)>,
        backward: bool,
        follow: FollowInfo,
    ) {
        let loop_head = self.ops.len();
        let mut guard_op: Option<(usize, u8, u8, u16)> = None;
        let mut disjoint_from_follow = false;
        if !backward && greedy {
            let (min_len, first) = atom_first_min(atom, self.modifiers, self.unicode);
            if min_len > 0 {
                guard_op = self.emit_first_guard(first);
                if guard_op.is_some()
                    && let FollowInfo::MustMatch { set, .. } = follow
                    && first.is_disjoint_from(&set)
                {
                    disjoint_from_follow = true;
                }
            }
        }
        let decision = if disjoint_from_follow {
            None
        } else {
            Some(self.emit(FastOp::new(OP_SPLIT_NEXT, 0, 0, u32::MAX)))
        };
        let body = self.ops.len();
        let advance_register = if atom.can_match_empty() {
            let register = self.allocate_register();
            self.emit(FastOp::new(OP_SAVE_POSITION, register, 0, 0));
            Some(register)
        } else {
            None
        };
        self.compile_iteration(atom, capture_range, backward);
        if let Some(register) = advance_register {
            self.emit(FastOp::new(OP_CHECK_ADVANCE, register, 0, 0));
        }
        if let Ok(target) = u32::try_from(loop_head) {
            self.emit(FastOp::new(OP_JUMP, 0, 0, target));
        } else {
            self.overflowed = true;
        }
        let after = self.ops.len();
        if let Some(decision_idx) = decision {
            self.patch_preferred_split(decision_idx, body, after, greedy);
        }
        if let Some(g) = guard_op {
            self.patch_guard(g, after);
        }
        if let Some(register) = advance_register {
            self.release_register(register);
        }
    }

    fn compile_iteration(&mut self, atom: &Atom, capture_range: Option<(u8, u8)>, backward: bool) {
        self.emit_capture_reset(capture_range);
        self.compile_atom(atom, backward, FollowInfo::Unknown);
    }

    fn emit_backward_guard(&mut self, backward: bool) {
        if backward {
            self.emit(FastOp::new(OP_PREV, 0, 0, 0));
        }
    }

    fn emit_capture_reset(&mut self, capture_range: Option<(u8, u8)>) {
        if let Some((from, to)) = capture_range {
            self.emit(FastOp::new(OP_RESET_CAPTURES, from, u16::from(to), 0));
        }
    }
}

fn term_is_infallible(term: &Term) -> bool {
    if term.quantifier.is_some_and(|q| q.minimum == 0) {
        return true;
    }
    if term.quantifier.is_none()
        && let Atom::Group { expression, .. } = &term.atom
    {
        return expression
            .alternatives
            .iter()
            .any(|seq| seq.iter().all(term_is_infallible));
    }
    false
}

fn atom_infallible_after_byte(atom: &Atom, byte: u8, mods: ModifierState) -> bool {
    if mods.ignore_case {
        return false;
    }
    let Atom::Group {
        modifiers,
        expression,
        ..
    } = atom
    else {
        return false;
    };
    if modifiers.is_some_and(|m| m.ignore_case) {
        return false;
    }
    let [seq] = expression.alternatives.as_slice() else {
        return false;
    };
    let Some((first, rest)) = seq.split_first() else {
        return false;
    };
    first.quantifier.is_none()
        && matches!(first.atom, Atom::Literal(cp) if cp == u32::from(byte))
        && rest.iter().all(term_is_infallible)
}

pub(crate) fn compile_fast(expression: &Expression, flags: RegExpFlags) -> Option<FastProgram> {
    FastBuilder::compile(expression, flags)
}
