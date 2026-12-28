//! Explicit-stack execution for the typed RegExp instruction program.
//!
//! This is a Rust port of the control model in pinned QuickJS
//! `libregexp.c` 2720-3364.  Backtracking state and capture/register undo
//! records live in fallible `Vec` storage; executing a pattern never recurses
//! through the Rust call stack and never delegates to a host regular-expression
//! engine.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::error::Error as StdError;
use core::fmt;
use core::ops::Range;

use super::{CharacterRange, ClassRepeat, CompiledRegExp, Instruction, RegExpFlags};
use crate::unicode::case::regexp_canonicalize as canonicalize;

pub(crate) const INTERRUPT_POLL_INTERVAL: u32 = 10_000;
pub(crate) const REQUIRED_PREFILTER_DELAY: u32 = 128;

/// One successful match. Every range is measured in UTF-16 code units.
/// Capture zero is the complete match; an unmatched group is `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegExpMatch {
    captures: Box<[Option<Range<usize>>]>,
}

impl RegExpMatch {
    #[must_use]
    pub fn captures(&self) -> &[Option<Range<usize>>] {
        &self.captures
    }

    #[must_use]
    pub fn capture(&self, index: usize) -> Option<&Range<usize>> {
        self.captures.get(index).and_then(Option::as_ref)
    }
}

/// A structurally invalid typed program. The compiler should make these
/// states unreachable; retaining the classification keeps future opcode work
/// fail-closed instead of turning malformed programs into false matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramError {
    EmptyProgram,
    ZeroCaptures,
    ProgramCounter { pc: usize },
    BranchTarget { pc: usize, target: usize },
    CaptureIndex { pc: usize, capture: u8 },
    CaptureRange { pc: usize, from: u8, to: u8 },
    EmptyBackReference { pc: usize },
    RegisterIndex { pc: usize, register: u8 },
    CounterRegisterExpected { pc: usize, register: u8 },
    PositionRegisterExpected { pc: usize, register: u8 },
    InvalidCharacter { pc: usize, value: u32 },
    InvalidCharacterRange { pc: usize, start: u32, end: u32 },
    AssertionStructure { pc: usize },
    IncompleteCapture { capture: u8 },
}

impl fmt::Display for ProgramError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::EmptyProgram => formatter.write_str("empty RegExp program"),
            Self::ZeroCaptures => {
                formatter.write_str("RegExp program has no complete-match capture")
            }
            Self::ProgramCounter { pc } => {
                write!(formatter, "RegExp program counter {pc} is out of bounds")
            }
            Self::BranchTarget { pc, target } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} targets invalid instruction {target}"
                )
            }
            Self::CaptureIndex { pc, capture } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} references capture {capture} out of bounds"
                )
            }
            Self::CaptureRange { pc, from, to } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} has invalid capture range {from}..={to}"
                )
            }
            Self::EmptyBackReference { pc } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} has no back-reference captures"
                )
            }
            Self::RegisterIndex { pc, register } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} references register {register} out of bounds"
                )
            }
            Self::CounterRegisterExpected { pc, register } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} requires counter register {register}"
                )
            }
            Self::PositionRegisterExpected { pc, register } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} requires position register {register}"
                )
            }
            Self::InvalidCharacter { pc, value } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} has invalid character U+{value:X}"
                )
            }
            Self::InvalidCharacterRange { pc, start, end } => write!(
                formatter,
                "RegExp instruction {pc} has invalid range U+{start:X}..=U+{end:X}"
            ),
            Self::AssertionStructure { pc } => {
                write!(
                    formatter,
                    "RegExp instruction {pc} has invalid lookaround structure"
                )
            }
            Self::IncompleteCapture { capture } => {
                write!(formatter, "RegExp capture {capture} has only one boundary")
            }
        }
    }
}

/// Failure to execute one compiled RegExp program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecError {
    StartOutOfBounds { start: usize, input_len: usize },
    OutOfMemory,
    Interrupted,
    InvalidProgram(ProgramError),
}

impl fmt::Display for ExecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::StartOutOfBounds { start, input_len } => {
                write!(
                    formatter,
                    "RegExp start {start} exceeds UTF-16 input length {input_len}"
                )
            }
            Self::OutOfMemory => formatter.write_str("out of memory during RegExp execution"),
            Self::Interrupted => formatter.write_str("RegExp execution interrupted"),
            Self::InvalidProgram(error) => error.fmt(formatter),
        }
    }
}

impl StdError for ExecError {}

impl From<ProgramError> for ExecError {
    fn from(error: ProgramError) -> Self {
        Self::InvalidProgram(error)
    }
}

/// Execute without an embedding interrupt hook.
pub fn execute(
    scratch: &ScratchCache,
    program: &CompiledRegExp,
    input: &[u16],
    start: usize,
) -> Result<Option<RegExpMatch>, ExecError> {
    execute_with_interrupt(scratch, program, input, start, || false)
}

/// Execute while polling `interrupted` every 10,000 dispatched control steps.
/// Returning `true` stops execution with [`ExecError::Interrupted`].
pub fn execute_with_interrupt<F>(
    scratch: &ScratchCache,
    program: &CompiledRegExp,
    input: &[u16],
    start: usize,
    mut interrupted: F,
) -> Result<Option<RegExpMatch>, ExecError>
where
    F: FnMut() -> bool,
{
    if program.fast().is_some() {
        let mut lease = scratch.lease();
        if lease.exec_utf16(program, input, start, &mut interrupted)? {
            return lease.to_match().map(Some);
        }
        return Ok(None);
    }
    execute_units(scratch, program, input, start, interrupted)
}

/// Execute a borrowed Latin-1 leaf directly; offsets remain UTF-16 units.
pub fn execute_latin1_with_interrupt<F: FnMut() -> bool>(
    scratch: &ScratchCache,
    program: &CompiledRegExp,
    input: &[u8],
    start: usize,
    mut interrupted: F,
) -> Result<Option<RegExpMatch>, ExecError> {
    if program.fast().is_some() {
        let mut lease = scratch.lease();
        if lease.exec_latin1(program, input, start, &mut interrupted)? {
            return lease.to_match().map(Some);
        }
        return Ok(None);
    }
    execute_units(scratch, program, input, start, interrupted)
}

fn execute_units<T: Copy + Into<u16>, F: FnMut() -> bool>(
    scratch: &ScratchCache,
    program: &CompiledRegExp,
    input: &[T],
    start: usize,
    interrupted: F,
) -> Result<Option<RegExpMatch>, ExecError> {
    match execute_search(scratch, program, input, start, interrupted) {
        Ok(result) => Ok(result),
        Err(ExecutionStop::Rejected) => Ok(None),
        Err(ExecutionStop::Error(error)) => Err(error),
    }
}

// A proved search rejection is control flow, not a guest interruption or an
// execution error. Keep it private while unwinding any active scratch lease.
pub(crate) enum ExecutionStop {
    Error(ExecError),
    Rejected,
}

impl From<ExecError> for ExecutionStop {
    fn from(error: ExecError) -> Self {
        Self::Error(error)
    }
}

impl From<ProgramError> for ExecutionStop {
    fn from(error: ProgramError) -> Self {
        Self::Error(error.into())
    }
}

pub(crate) fn poll_interrupt<F: FnMut() -> bool>(
    interrupted: &mut F,
) -> Result<u32, ExecutionStop> {
    if interrupted() {
        Err(ExecError::Interrupted.into())
    } else {
        Ok(INTERRUPT_POLL_INTERVAL)
    }
}

fn execute_search<T: Copy + Into<u16>, F: FnMut() -> bool>(
    scratch: &ScratchCache,
    program: &CompiledRegExp,
    input: &[T],
    start: usize,
    mut interrupted: F,
) -> Result<Option<RegExpMatch>, ExecutionStop> {
    #[cfg(test)]
    validate_program(program)?;
    if start > input.len() {
        return Err(ExecError::StartOutOfBounds {
            start,
            input_len: input.len(),
        }
        .into());
    }

    let flags = program.flags();
    let unicode = flags.is_unicode();
    let sticky = flags.contains(RegExpFlags::STICKY);
    let mut candidate = normalize_start(input, start, unicode);
    let search = program.search();
    if search.anchored && candidate != 0 {
        return Ok(None);
    }
    if search.minimum > input.len() - candidate {
        return Ok(None);
    }
    let fixed_start = sticky || search.anchored;
    if fixed_start && candidate < input.len() && !search.first.contains(input[candidate].into()) {
        return Ok(None);
    }
    // Let a cheap single-start match finish before searching its suffix. Use
    // one early checkpoint to retain required-literal rejection before an
    // expensive backtracking attempt, without a new per-step budget counter.
    let initial_start = candidate;
    let mut deferred = if fixed_start {
        search.required.as_ref()
    } else {
        None
    };
    let first_checkpoint = if deferred.is_some() {
        REQUIRED_PREFILTER_DELAY
    } else {
        INTERRUPT_POLL_INTERVAL
    };
    let mut checkpoint = || {
        if let Some(required) = deferred.take() {
            let mut interrupt_only = || poll_interrupt(&mut interrupted);
            let mut scanner = Poller::new(&mut interrupt_only);
            scanner.remaining = INTERRUPT_POLL_INTERVAL - REQUIRED_PREFILTER_DELAY;
            let last_start = required
                .max_prefix
                .map_or(input.len(), |prefix| initial_start.saturating_add(prefix));
            if find_literal(
                input,
                &required.units,
                initial_start,
                last_start,
                &mut scanner,
            )?
            .is_none()
            {
                return Err(ExecutionStop::Rejected);
            }
            // Preserve partial polling progress made by the proof scan.
            return Ok(scanner.remaining);
        }
        poll_interrupt(&mut interrupted)
    };
    let mut poller = Poller::new(&mut checkpoint);
    poller.remaining = first_checkpoint;
    if let crate::compiler::search::FastPlan::Literal(exact) = &search.fast_plan
        && !exact.ignore_case_ascii
    {
        let literal = &*exact.units;
        let last_start = if fixed_start {
            candidate
        } else {
            input.len() - literal.len()
        };
        let found = find_literal(input, literal, candidate, last_start, &mut poller)?;
        return match found {
            Some(position) => {
                let mut captures = Vec::new();
                captures
                    .try_reserve_exact(1)
                    .map_err(|_| ExecError::OutOfMemory)?;
                captures.push(Some(position..position + literal.len()));
                Ok(Some(RegExpMatch {
                    captures: captures.into_boxed_slice(),
                }))
            }
            _ => Ok(None),
        };
    }
    // Unanchored searches retain the eager proof to avoid retrying starts when
    // a required substring is absent. Single-start searches defer it above.
    if !fixed_start
        && let Some(required) = &search.required
        && !required.ignore_case_ascii
    {
        let Some(position) = find_literal(
            input,
            &required.units,
            candidate,
            input.len().saturating_sub(required.units.len()),
            &mut poller,
        )?
        else {
            return Ok(None);
        };
        if let Some(prefix) = required.max_prefix {
            let lower = position.saturating_sub(prefix);
            // A required substring can be in the middle of a match. Only its
            // proven maximum prefix bounds the earliest possible start.
            while candidate < lower {
                poller.step()?;
                candidate = advance_string_index(input, candidate, unicode);
            }
        }
    }
    let mut state = None;
    loop {
        while candidate < input.len() && !search.first.contains(input[candidate].into()) {
            if sticky || search.anchored {
                return Ok(None);
            }
            poller.step()?;
            candidate = advance_string_index(input, candidate, unicode);
        }
        if search.minimum > input.len() - candidate {
            return Ok(None);
        }
        if state.is_none() {
            state = Some(Scratch::acquire(
                scratch,
                program.capture_count(),
                program.register_count(),
                candidate,
            )?);
        }
        let state = &mut state.as_mut().expect("attempt state was initialized").state;
        state.reset(candidate);
        if let Some(result) = run_attempt(program, input, unicode, &mut poller, state)? {
            return Ok(Some(result));
        }
        if sticky || search.anchored || candidate == input.len() {
            return Ok(None);
        }
        candidate = advance_string_index(input, candidate, unicode);
    }
}

fn find_literal<T: Copy + Into<u16>, F: FnMut() -> Result<u32, ExecutionStop>>(
    input: &[T],
    literal: &[u16],
    start: usize,
    last_start: usize,
    poller: &mut Poller<'_, F>,
) -> Result<Option<usize>, ExecutionStop> {
    if literal.len() > input.len() - start {
        return Ok(None);
    }
    let Some((&first, suffix)) = literal.split_first() else {
        return Ok(Some(start));
    };
    let last_start = last_start.min(input.len() - literal.len());
    let mut position = start;
    while position <= last_start {
        // Scan only as far as the next checkpoint. Common first-unit misses
        // need one comparison, without a polling branch or suffix iterator
        // setup for every unit. Charge all inspected units before proceeding.
        let end = (last_start + 1).min(position.saturating_add(poller.remaining as usize));
        let found = input[position..end]
            .iter()
            .position(|unit| (*unit).into() == first);
        let inspected = found.map_or(end - position, |offset| offset + 1);
        poller.advance(inspected as u32)?;
        let Some(offset) = found else {
            position = end;
            continue;
        };
        position += offset;
        let mut matched = true;
        for (offset, expected) in suffix.iter().enumerate() {
            poller.step()?;
            if input[position + offset + 1].into() != *expected {
                matched = false;
                break;
            }
        }
        if matched {
            return Ok(Some(position));
        }
        position += 1;
    }
    Ok(None)
}

fn validate_ranges(ranges: &[CharacterRange], pc: usize) -> Result<(), ExecError> {
    for range in ranges {
        if range.start > range.end || range.end > 0x10_ffff {
            return Err(ProgramError::InvalidCharacterRange {
                pc,
                start: range.start,
                end: range.end,
            }
            .into());
        }
    }
    Ok(())
}

fn repeat_next<T: Copy + Into<u16>>(
    repeat: &ClassRepeat,
    input: &[T],
    position: usize,
    unicode: bool,
) -> Option<usize> {
    let (mut character, next) = read_character(input, position, unicode)?;
    let matched = if character < 128 {
        repeat.ascii[(character / 64) as usize] & (1 << (character % 64)) != 0
    } else {
        if repeat.ignore_case {
            character = canonicalize(character, unicode);
        }
        range_contains(&repeat.ranges, character) != repeat.inverted
    };
    matched.then_some(next)
}

pub(super) fn validate_program(program: &CompiledRegExp) -> Result<(), ExecError> {
    const NO_ASSERTION_SCOPE: usize = usize::MAX;

    let instructions = program.instructions();
    if instructions.is_empty() {
        return Err(ProgramError::EmptyProgram.into());
    }
    if program.capture_count() == 0 {
        return Err(ProgramError::ZeroCaptures.into());
    }
    let capture_count = program.capture_count();
    let register_count = program.register_count();
    let mut assertions = Vec::new();
    let mut assertion_scopes = Vec::new();
    assertion_scopes
        .try_reserve_exact(instructions.len())
        .map_err(|_| ExecError::OutOfMemory)?;

    for (pc, instruction) in instructions.iter().enumerate() {
        // A begin PC is unique, so the innermost assertion identifies the
        // complete active assertion chain and distinguishes sibling regions.
        assertion_scopes.push(
            assertions
                .last()
                .map_or(NO_ASSERTION_SCOPE, |(begin, _, _)| *begin),
        );
        let target = match instruction {
            Instruction::Jump { target } => Some(*target),
            Instruction::Split { first, second } => {
                for target in [*first, *second] {
                    if target >= instructions.len() {
                        return Err(ProgramError::BranchTarget { pc, target }.into());
                    }
                }
                None
            }
            Instruction::Loop { target, .. } => Some(*target),
            Instruction::LookAhead {
                negative, target, ..
            } => {
                assertions
                    .try_reserve(1)
                    .map_err(|_| ExecError::OutOfMemory)?;
                assertions.push((pc, *negative, *target));
                Some(*target)
            }
            _ => None,
        };
        if let Some(target) = target
            && target >= instructions.len()
        {
            return Err(ProgramError::BranchTarget { pc, target }.into());
        }

        match instruction {
            Instruction::Char { value, .. } if *value > 0x10_ffff => {
                return Err(ProgramError::InvalidCharacter { pc, value: *value }.into());
            }
            Instruction::ClassRepeat(repeat) => validate_ranges(&repeat.ranges, pc)?,
            Instruction::Range { ranges, .. } => {
                for range in ranges {
                    if range.start > range.end || range.end > 0x10_ffff {
                        return Err(ProgramError::InvalidCharacterRange {
                            pc,
                            start: range.start,
                            end: range.end,
                        }
                        .into());
                    }
                }
            }
            Instruction::SaveStart { capture } | Instruction::SaveEnd { capture }
                if *capture >= capture_count =>
            {
                return Err(ProgramError::CaptureIndex {
                    pc,
                    capture: *capture,
                }
                .into());
            }
            Instruction::ResetCaptures { from, to } if from > to || *to >= capture_count => {
                return Err(ProgramError::CaptureRange {
                    pc,
                    from: *from,
                    to: *to,
                }
                .into());
            }
            Instruction::BackReference { captures, .. }
            | Instruction::BackwardBackReference { captures, .. } => {
                if captures.is_empty() {
                    return Err(ProgramError::EmptyBackReference { pc }.into());
                }
                for capture in captures {
                    if *capture >= capture_count {
                        return Err(ProgramError::CaptureIndex {
                            pc,
                            capture: *capture,
                        }
                        .into());
                    }
                }
            }
            Instruction::LookAheadEnd { negative } => {
                let Some((begin, expected_negative, target)) = assertions.pop() else {
                    return Err(ProgramError::AssertionStructure { pc }.into());
                };
                if expected_negative != *negative || target != pc + 1 || begin >= pc {
                    return Err(ProgramError::AssertionStructure { pc }.into());
                }
            }
            Instruction::SetRegister { register, .. }
            | Instruction::Loop { register, .. }
            | Instruction::SavePosition { register }
            | Instruction::CheckAdvance { register }
                if *register >= register_count =>
            {
                return Err(ProgramError::RegisterIndex {
                    pc,
                    register: *register,
                }
                .into());
            }
            _ => {}
        }
    }
    if let Some((pc, _, _)) = assertions.pop() {
        return Err(ProgramError::AssertionStructure { pc }.into());
    }

    for (pc, instruction) in instructions.iter().enumerate() {
        let scope = assertion_scopes[pc];
        let validate_target = |target: usize| -> Result<(), ExecError> {
            if assertion_scopes[target] != scope {
                return Err(ProgramError::AssertionStructure { pc }.into());
            }
            Ok(())
        };
        match instruction {
            Instruction::Jump { target } | Instruction::Loop { target, .. } => {
                validate_target(*target)?;
            }
            Instruction::Split { first, second } => {
                validate_target(*first)?;
                validate_target(*second)?;
            }
            Instruction::LookAhead { target, .. } => {
                validate_target(*target)?;
            }
            Instruction::Match if scope != NO_ASSERTION_SCOPE => {
                return Err(ProgramError::AssertionStructure { pc }.into());
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) struct Poller<'a, F: ?Sized> {
    pub(crate) remaining: u32,
    checkpoint: &'a mut F,
}

impl<'a, F> Poller<'a, F>
where
    F: ?Sized + FnMut() -> Result<u32, ExecutionStop>,
{
    pub(crate) fn new(checkpoint: &'a mut F) -> Self {
        Self {
            remaining: INTERRUPT_POLL_INTERVAL,
            checkpoint,
        }
    }

    #[inline(always)]
    pub(crate) fn step(&mut self) -> Result<(), ExecutionStop> {
        self.advance(1)
    }

    #[inline(always)]
    pub(crate) fn advance(&mut self, steps: u32) -> Result<(), ExecutionStop> {
        debug_assert!(steps > 0 && steps <= self.remaining);
        self.remaining -= steps;
        if self.remaining == 0 {
            self.refill()?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn charge(&mut self, mut steps: usize) -> Result<(), ExecutionStop> {
        while steps > 0 {
            let take = steps.min(self.remaining as usize);
            self.advance(take as u32)?;
            steps -= take;
        }
        Ok(())
    }

    // Keep required-literal scans and host callbacks out of every character's
    // decrement-and-branch path, even when the checkpoint closure grows.
    #[cold]
    #[inline(never)]
    fn refill(&mut self) -> Result<(), ExecutionStop> {
        self.remaining = (self.checkpoint)()?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegisterValue {
    Unset,
    Counter(u32),
    Position(usize),
}

#[derive(Clone, Copy, Debug)]
enum Undo {
    Capture {
        slot: u16,
        prev_stamp: u32,
        previous: Option<usize>,
    },
    Register {
        register: u8,
        prev_stamp: u32,
        previous: RegisterValue,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ControlKind {
    Split {
        pc: usize,
    },
    LookAhead {
        negative: bool,
        target: usize,
    },
    /// `limit` is the minimum endpoint for greedy rollback, or the remaining
    /// optional character count for lazy expansion (usize::MAX is unbounded).
    Repeat {
        pc: usize,
        limit: usize,
        greedy: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ControlFrame {
    pub(crate) kind: ControlKind,
    pub(crate) position: usize,
    pub(crate) undo_len: usize,
    pub(crate) checkpoint: u32,
}

pub(crate) struct AttemptState {
    pub(crate) pc: usize,
    pub(crate) position: usize,
    pub(crate) current_checkpoint: u32,
    next_checkpoint: u32,
    pub(crate) captures_dirty: bool,
    pub(crate) registers_dirty: bool,
    pub(crate) captures: Vec<Option<usize>>,
    pub(crate) registers: Vec<RegisterValue>,
    /// Per-slot checkpoint stamps: capture slots occupy `0..captures.len()`
    /// and registers occupy `captures.len()..captures.len() + registers.len()`.
    /// Zero means never recorded in any active checkpoint; active frames get
    /// strictly increasing non-zero IDs. Allocated lazily when the first
    /// control frame is pushed, so non-backtracking matches pay neither
    /// allocation nor reset cost.
    stamps: Vec<u32>,
    undo: Vec<Undo>,
    pub(crate) controls: Vec<ControlFrame>,
}

impl Default for AttemptState {
    fn default() -> Self {
        Self {
            pc: 0,
            position: 0,
            current_checkpoint: 0,
            next_checkpoint: 1,
            captures_dirty: false,
            registers_dirty: false,
            captures: Vec::new(),
            registers: Vec::new(),
            stamps: Vec::new(),
            undo: Vec::new(),
            controls: Vec::new(),
        }
    }
}

// Storage-independent policy: one bounded spare, with no borrow held while the
// executor uses it.
const MAX_SCRATCH_BYTES: usize = 32 * 1024;

/// Reusable execution workspace owned by the caller, shared across programs.
///
/// A cache retains at most one workspace of 32 KiB. Executions release the
/// storage borrow before matching or invoking interrupt hooks, so the same
/// cache supports reentrant execution without locks or additional ownership.
#[derive(Default)]
pub struct ScratchCache {
    spare: RefCell<Option<AttemptState>>,
}

impl ScratchCache {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            spare: RefCell::new(None),
        }
    }

    /// Borrow a reusable execution lease for one or many sequential matches.
    /// The underlying scratch buffer is taken lazily only if a pattern enters
    /// the general VM, and returned when the lease drops.
    #[inline]
    #[must_use]
    pub fn lease(&self) -> ScratchLease<'_> {
        ScratchLease {
            cache: self,
            state: None,
            fast_span: None,
            matched_captures: 0,
        }
    }

    /// Direct exclusive-borrow span search on Latin-1 without `RefCell` or
    /// `ScratchLease` drop churn. Respects `interrupted` on inputs exceeding
    /// `INTERRUPT_POLL_INTERVAL` and in the general VM.
    #[inline]
    pub fn find_latin1_mut<F: FnMut() -> bool>(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        mut interrupted: F,
    ) -> Result<Option<Range<usize>>, ExecError> {
        self.find_latin1_dyn(program, input, start, &mut interrupted)
    }

    /// Concrete non-generic span search on Latin-1 using an atomic interrupt flag
    /// (prevents closure monomorphization and keeps caller code compact).
    #[inline(never)]
    pub fn find_latin1_atomic(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        interrupt: &core::sync::atomic::AtomicBool,
    ) -> Result<Option<Range<usize>>, ExecError> {
        let mut poll = || interrupt.load(core::sync::atomic::Ordering::Relaxed);
        self.find_latin1_dyn(program, input, start, &mut poll)
    }

    #[inline(never)]
    fn find_latin1_dyn(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        interrupted: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Range<usize>>, ExecError> {
        if start > input.len() {
            return Err(ExecError::StartOutOfBounds {
                start,
                input_len: input.len(),
            });
        }
        let search = program.search();
        let sticky = program.flags().contains(RegExpFlags::STICKY);
        let fixed_start = sticky || search.anchored;
        if search.anchored && start != 0 {
            return Ok(None);
        }
        let rem = input.len() - start;
        if search.minimum > rem {
            return Ok(None);
        }
        if rem <= INTERRUPT_POLL_INTERVAL as usize {
            match &search.fast_plan {
                crate::compiler::search::FastPlan::Literal(lit) => {
                    return Ok(crate::fast_exec::exec_exact_literal_latin1_unpolled(
                        lit,
                        input,
                        start,
                        fixed_start,
                    ));
                }
                crate::compiler::search::FastPlan::SingleClassRepeat(rep) => {
                    return Ok(crate::fast_exec::exec_single_class_repeat_latin1_unpolled(
                        rep,
                        &search.first,
                        search.first_fast,
                        input,
                        start,
                        sticky,
                    ));
                }
                crate::compiler::search::FastPlan::StartOrEndClass {
                    start_prefix,
                    end_suffix,
                } => {
                    return Ok(crate::fast_exec::exec_start_or_end_class_latin1_unpolled(
                        start_prefix.as_deref(),
                        end_suffix,
                        input,
                        start,
                        sticky,
                    ));
                }
                crate::compiler::search::FastPlan::None => {}
            }
            if let Some(dfa) = program.dfa() {
                return Ok(dfa.find_from_unpolled(input, start, fixed_start, search));
            }
        }
        let Some(fast) = program.fast() else {
            return Ok(
                execute_latin1_with_interrupt(self, program, input, start, interrupted)?
                    .and_then(|m| m.capture(0).cloned()),
            );
        };
        let state_slot = self.spare.get_mut();
        let result = if fast.has_backref {
            crate::fast_exec::execute_fast_latin1::<false>(
                state_slot,
                &ScratchCache::new(),
                program,
                fast,
                input,
                start,
                interrupted,
            )
        } else {
            crate::fast_exec::execute_fast_latin1::<true>(
                state_slot,
                &ScratchCache::new(),
                program,
                fast,
                input,
                start,
                interrupted,
            )
        };
        if let Some(st) = state_slot.as_mut()
            && !Self::prepare_return(st)
        {
            *state_slot = None;
        }
        match result {
            Ok(span) => Ok(span),
            Err(ExecutionStop::Rejected) => Ok(None),
            Err(ExecutionStop::Error(e)) => Err(e),
        }
    }

    /// Direct exclusive-borrow capturing execution on Latin-1 without `RefCell`
    /// borrow or `ScratchLease` drop/put_prepared churn.
    #[inline]
    #[allow(clippy::type_complexity)]
    pub fn exec_latin1_mut<F: FnMut() -> bool>(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        mut interrupted: F,
    ) -> Result<Option<(Range<usize>, &[Option<usize>])>, ExecError> {
        self.exec_latin1_dyn(program, input, start, &mut interrupted)
    }

    /// Concrete non-generic capturing execution on Latin-1 using an atomic
    /// interrupt flag (prevents caller bloat and hits unpolled `OnePassDfa`
    /// directly for short inputs).
    #[inline(never)]
    #[allow(clippy::type_complexity)]
    pub fn exec_latin1_atomic(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        interrupt: &core::sync::atomic::AtomicBool,
    ) -> Result<Option<(Range<usize>, &[Option<usize>])>, ExecError> {
        let mut poll = || interrupt.load(core::sync::atomic::Ordering::Relaxed);
        self.exec_latin1_dyn(program, input, start, &mut poll)
    }

    #[inline(never)]
    #[allow(clippy::type_complexity)]
    fn exec_latin1_dyn(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        interrupted: &mut dyn FnMut() -> bool,
    ) -> Result<Option<(Range<usize>, &[Option<usize>])>, ExecError> {
        if start > input.len() {
            return Err(ExecError::StartOutOfBounds {
                start,
                input_len: input.len(),
            });
        }
        let search = program.search();
        let sticky = program.flags().contains(RegExpFlags::STICKY);
        let fixed_start = sticky || search.anchored;
        if search.anchored && start != 0 {
            return Ok(None);
        }
        let rem = input.len() - start;
        if search.minimum > rem {
            return Ok(None);
        }
        if rem <= INTERRUPT_POLL_INTERVAL as usize
            && let Some(onepass) = program.onepass()
        {
            let state_slot = self.spare.get_mut();
            let st = state_slot.get_or_insert_with(AttemptState::default);
            st.ensure_captures(program.capture_count())?;
            return match onepass.exec_unpolled(input, start, fixed_start, search, &mut st.captures)
            {
                Some(span) => Ok(Some((span, &st.captures))),
                None => Ok(None),
            };
        }
        let Some(fast) = program.fast() else {
            return Err(ExecError::InvalidProgram(ProgramError::EmptyProgram));
        };
        let state_slot = self.spare.get_mut();
        let result = if program.capture_count() == 1 && !fast.has_backref {
            crate::fast_exec::execute_fast_latin1::<true>(
                state_slot,
                &ScratchCache::new(),
                program,
                fast,
                input,
                start,
                interrupted,
            )
        } else {
            crate::fast_exec::execute_fast_latin1::<false>(
                state_slot,
                &ScratchCache::new(),
                program,
                fast,
                input,
                start,
                interrupted,
            )
        };
        match result {
            Ok(Some(span)) => {
                let raw = state_slot.as_ref().map_or(&[][..], |s| &s.captures);
                Ok(Some((span, raw)))
            }
            Ok(None) | Err(ExecutionStop::Rejected) => {
                if let Some(st) = state_slot.as_mut()
                    && !Self::prepare_return(st)
                {
                    *state_slot = None;
                }
                Ok(None)
            }
            Err(ExecutionStop::Error(e)) => {
                if let Some(st) = state_slot.as_mut()
                    && !Self::prepare_return(st)
                {
                    *state_slot = None;
                }
                Err(e)
            }
        }
    }

    /// Trim scratch buffers after reading captures from `exec_latin1_mut` if
    /// they exceeded `MAX_SCRATCH_BYTES`.
    #[inline]
    pub fn trim_if_oversized(&mut self) {
        let state_slot = self.spare.get_mut();
        if let Some(st) = state_slot.as_mut()
            && !Self::prepare_return(st)
        {
            *state_slot = None;
        }
    }

    pub(crate) fn take(&self) -> Option<AttemptState> {
        self.spare.borrow_mut().take()
    }

    // Check the bound and clear the workspace before borrowing cache storage.
    fn prepare_return(state: &mut AttemptState) -> bool {
        let bytes = state
            .captures
            .capacity()
            .saturating_mul(size_of::<Option<usize>>())
            .saturating_add(
                state
                    .registers
                    .capacity()
                    .saturating_mul(size_of::<RegisterValue>()),
            )
            .saturating_add(state.stamps.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(state.undo.capacity().saturating_mul(size_of::<Undo>()))
            .saturating_add(
                state
                    .controls
                    .capacity()
                    .saturating_mul(size_of::<ControlFrame>()),
            );
        if bytes > MAX_SCRATCH_BYTES {
            return false;
        }
        state.reset_fast(0);
        true
    }

    // The caller has prepared this workspace outside the storage borrow.
    fn put_prepared(&self, state: &mut AttemptState) {
        let mut spare = self.spare.borrow_mut();
        if spare.is_none() {
            *spare = Some(core::mem::take(state));
        }
    }
}

/// Zero-allocation execution lease over a [`ScratchCache`].
///
/// Reuses one `AttemptState` across repeated matches (such as global `replace`,
/// `match`, or `split`) without returning to the cache or allocating a
/// `Box<[Option<Range<usize>>]>` per match.
pub struct ScratchLease<'a> {
    cache: &'a ScratchCache,
    state: Option<AttemptState>,
    fast_span: Option<Range<usize>>,
    matched_captures: usize,
}

impl Drop for ScratchLease<'_> {
    #[inline]
    fn drop(&mut self) {
        if let Some(mut state) = self.state.take()
            && ScratchCache::prepare_return(&mut state)
        {
            self.cache.put_prepared(&mut state);
        }
    }
}

impl ScratchLease<'_> {
    /// Find only the full-match span on Latin-1 input without allocating
    /// capture output. Skips capture-slot writes when the program has no
    /// backreferences.
    #[inline]
    pub fn find_latin1<F: FnMut() -> bool>(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        mut interrupted: F,
    ) -> Result<Option<Range<usize>>, ExecError> {
        let Some(fast) = program.fast() else {
            return Ok(execute_latin1_with_interrupt(
                self.cache,
                program,
                input,
                start,
                interrupted,
            )?
            .and_then(|m| m.capture(0).cloned()));
        };
        let cache = self.cache;
        let result = if fast.has_backref {
            crate::fast_exec::execute_fast_latin1::<false>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        } else {
            crate::fast_exec::execute_fast_latin1::<true>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        };
        match result {
            Ok(span) => Ok(span),
            Err(ExecutionStop::Rejected) => Ok(None),
            Err(ExecutionStop::Error(e)) => Err(e),
        }
    }

    /// Fast span search on Latin-1 input, bypassing `Poller` and
    /// `FastProgram` dispatch for `FastPlan` and `Latin1Dfa` programs on inputs
    /// within `INTERRUPT_POLL_INTERVAL`, and falling back to polled
    /// [`Self::find_latin1`] on longer inputs.
    #[inline]
    pub fn find_latin1_fast<F: FnMut() -> bool>(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        interrupted: F,
    ) -> Result<Option<Range<usize>>, ExecError> {
        if start > input.len() {
            return Err(ExecError::StartOutOfBounds {
                start,
                input_len: input.len(),
            });
        }
        let search = program.search();
        let sticky = program.flags().contains(RegExpFlags::STICKY);
        let fixed_start = sticky || search.anchored;
        if search.anchored && start != 0 {
            return Ok(None);
        }
        let rem = input.len() - start;
        if search.minimum > rem {
            return Ok(None);
        }
        if rem <= INTERRUPT_POLL_INTERVAL as usize {
            match &search.fast_plan {
                crate::compiler::search::FastPlan::Literal(lit) => {
                    return Ok(crate::fast_exec::exec_exact_literal_latin1_unpolled(
                        lit,
                        input,
                        start,
                        fixed_start,
                    ));
                }
                crate::compiler::search::FastPlan::SingleClassRepeat(rep) => {
                    return Ok(crate::fast_exec::exec_single_class_repeat_latin1_unpolled(
                        rep,
                        &search.first,
                        search.first_fast,
                        input,
                        start,
                        sticky,
                    ));
                }
                crate::compiler::search::FastPlan::StartOrEndClass {
                    start_prefix,
                    end_suffix,
                } => {
                    return Ok(crate::fast_exec::exec_start_or_end_class_latin1_unpolled(
                        start_prefix.as_deref(),
                        end_suffix,
                        input,
                        start,
                        sticky,
                    ));
                }
                crate::compiler::search::FastPlan::None => {}
            }
            if let Some(dfa) = program.dfa() {
                return Ok(dfa.find_from_unpolled(input, start, fixed_start, search));
            }
        }
        self.find_latin1(program, input, start, interrupted)
    }

    /// Find only the full-match span on UTF-16 input without allocating
    /// capture output.
    #[inline]
    pub fn find_utf16<F: FnMut() -> bool>(
        &mut self,
        program: &CompiledRegExp,
        input: &[u16],
        start: usize,
        mut interrupted: F,
    ) -> Result<Option<Range<usize>>, ExecError> {
        let Some(fast) = program.fast() else {
            return Ok(
                execute_with_interrupt(self.cache, program, input, start, interrupted)?
                    .and_then(|m| m.capture(0).cloned()),
            );
        };
        let cache = self.cache;
        let result = if fast.has_backref {
            crate::fast_exec::execute_fast_utf16::<false>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        } else {
            crate::fast_exec::execute_fast_utf16::<true>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        };
        match result {
            Ok(span) => Ok(span),
            Err(ExecutionStop::Rejected) => Ok(None),
            Err(ExecutionStop::Error(e)) => Err(e),
        }
    }

    /// Execute on Latin-1 input, storing captures inside this lease (zero heap
    /// allocation for the match result). Returns `true` on match.
    #[inline]
    pub fn exec_latin1<F: FnMut() -> bool>(
        &mut self,
        program: &CompiledRegExp,
        input: &[u8],
        start: usize,
        mut interrupted: F,
    ) -> Result<bool, ExecError> {
        self.fast_span = None;
        self.matched_captures = 0;
        let Some(fast) = program.fast() else {
            return Err(ExecError::InvalidProgram(ProgramError::EmptyProgram));
        };
        let cache = self.cache;
        let result = if program.capture_count() == 1 && !fast.has_backref {
            crate::fast_exec::execute_fast_latin1::<true>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        } else {
            crate::fast_exec::execute_fast_latin1::<false>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        };
        match result {
            Ok(Some(span)) => {
                self.fast_span = Some(span);
                self.matched_captures = usize::from(program.capture_count());
                Ok(true)
            }
            Ok(None) | Err(ExecutionStop::Rejected) => Ok(false),
            Err(ExecutionStop::Error(e)) => Err(e),
        }
    }

    /// Execute on UTF-16 input, storing captures inside this lease.
    #[inline]
    pub fn exec_utf16<F: FnMut() -> bool>(
        &mut self,
        program: &CompiledRegExp,
        input: &[u16],
        start: usize,
        mut interrupted: F,
    ) -> Result<bool, ExecError> {
        self.fast_span = None;
        self.matched_captures = 0;
        let Some(fast) = program.fast() else {
            return Err(ExecError::InvalidProgram(ProgramError::EmptyProgram));
        };
        let cache = self.cache;
        let result = if program.capture_count() == 1 && !fast.has_backref {
            crate::fast_exec::execute_fast_utf16::<true>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        } else {
            crate::fast_exec::execute_fast_utf16::<false>(
                &mut self.state,
                cache,
                program,
                fast,
                input,
                start,
                &mut interrupted,
            )
        };
        match result {
            Ok(Some(span)) => {
                self.fast_span = Some(span);
                self.matched_captures = usize::from(program.capture_count());
                Ok(true)
            }
            Ok(None) | Err(ExecutionStop::Rejected) => Ok(false),
            Err(ExecutionStop::Error(e)) => Err(e),
        }
    }

    /// Number of captures from the last successful `exec_*` call (including capture 0).
    #[inline]
    #[must_use]
    pub const fn capture_count(&self) -> usize {
        self.matched_captures
    }

    /// Full-match span (capture 0) and raw sub-capture slot pairs (`[s0, e0, s1, e1, ...]`)
    /// from the last successful `exec_*` call.
    #[inline]
    #[must_use]
    pub fn raw_captures(&self) -> (Option<Range<usize>>, &[Option<usize>]) {
        let raw = self.state.as_ref().map_or(&[][..], |s| &s.captures);
        (self.fast_span.clone(), raw)
    }

    /// Capture range `index` from the last successful `exec_*` call.
    #[inline]
    #[must_use]
    pub fn capture(&self, index: usize) -> Option<Range<usize>> {
        if index == 0 {
            return self.fast_span.clone();
        }
        if index >= self.matched_captures {
            return None;
        }
        let state = self.state.as_ref()?;
        let start = state.captures.get(index * 2).copied().flatten()?;
        let end = state.captures.get(index * 2 + 1).copied().flatten()?;
        (start <= end).then_some(start..end)
    }

    /// Materialize the last match as an owned [`RegExpMatch`].
    pub fn to_match(&self) -> Result<RegExpMatch, ExecError> {
        let count = self.matched_captures;
        let mut captures = Vec::new();
        captures
            .try_reserve_exact(count)
            .map_err(|_| ExecError::OutOfMemory)?;
        captures.push(self.fast_span.clone());
        if count > 1 {
            let state = self
                .state
                .as_ref()
                .ok_or(ProgramError::IncompleteCapture { capture: 1 })?;
            for capture in 1..count {
                let start = state.captures[capture * 2];
                let end = state.captures[capture * 2 + 1];
                let range = match (start, end) {
                    (None, None) => None,
                    (Some(s), Some(e)) if s <= e => Some(s..e),
                    _ => {
                        return Err(ProgramError::IncompleteCapture {
                            capture: capture as u8,
                        }
                        .into());
                    }
                };
                captures.push(range);
            }
        }
        Ok(RegExpMatch {
            captures: captures.into_boxed_slice(),
        })
    }
}

struct Scratch<'a> {
    state: AttemptState,
    cache: &'a ScratchCache,
}

impl<'a> Scratch<'a> {
    fn acquire(
        cache: &'a ScratchCache,
        captures: u8,
        registers: u8,
        position: usize,
    ) -> Result<Self, ExecError> {
        let mut state = cache.take().unwrap_or_default();
        state.prepare(captures, registers, position)?;
        Ok(Self { state, cache })
    }
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        if ScratchCache::prepare_return(&mut self.state) {
            self.cache.put_prepared(&mut self.state);
        }
    }
}

impl AttemptState {
    fn reset(&mut self, position: usize) {
        self.pc = 0;
        self.position = position;
        self.current_checkpoint = 0;
        self.captures.fill(None);
        self.registers.fill(RegisterValue::Unset);
        self.captures_dirty = false;
        self.registers_dirty = false;
        self.undo.clear();
        self.controls.clear();
    }

    #[inline]
    pub(crate) fn reset_fast(&mut self, position: usize) {
        self.pc = 0;
        self.position = position;
        self.current_checkpoint = 0;
        if self.captures_dirty {
            self.captures.fill(None);
            self.captures_dirty = false;
        }
        if self.registers_dirty {
            self.registers.fill(RegisterValue::Unset);
            self.registers_dirty = false;
        }
        if !self.undo.is_empty() {
            self.undo.clear();
        }
        if !self.controls.is_empty() {
            self.controls.clear();
        }
    }

    #[cfg(test)]
    fn new(capture_count: u8, register_count: u8, position: usize) -> Result<Self, ExecError> {
        let mut state = Self::default();
        state.prepare(capture_count, register_count, position)?;
        Ok(state)
    }

    #[cold]
    #[inline(never)]
    fn grow_captures(&mut self, capture_slots: usize) -> Result<(), ExecError> {
        self.captures
            .try_reserve_exact(capture_slots - self.captures.len())
            .map_err(|_| ExecError::OutOfMemory)?;
        self.captures.resize(capture_slots, None);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn grow_registers(&mut self, reg_slots: usize) -> Result<(), ExecError> {
        self.registers
            .try_reserve_exact(reg_slots - self.registers.len())
            .map_err(|_| ExecError::OutOfMemory)?;
        self.registers.resize(reg_slots, RegisterValue::Unset);
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn ensure_captures(&mut self, capture_count: u8) -> Result<(), ExecError> {
        let capture_slots = usize::from(capture_count) * 2;
        if self.captures.len() < capture_slots {
            self.grow_captures(capture_slots)?;
        }
        self.captures_dirty = true;
        Ok(())
    }

    #[inline]
    pub(crate) fn prepare(
        &mut self,
        capture_count: u8,
        register_count: u8,
        position: usize,
    ) -> Result<(), ExecError> {
        let capture_slots = usize::from(capture_count) * 2;
        if self.captures_dirty {
            self.captures.fill(None);
            self.captures_dirty = false;
        }
        if self.captures.len() < capture_slots {
            self.grow_captures(capture_slots)?;
        } else if self.captures.len() > capture_slots {
            self.captures.truncate(capture_slots);
        }

        let reg_slots = usize::from(register_count);
        if self.registers_dirty {
            self.registers.fill(RegisterValue::Unset);
            self.registers_dirty = false;
        }
        if self.registers.len() < reg_slots {
            self.grow_registers(reg_slots)?;
        } else if self.registers.len() > reg_slots {
            self.registers.truncate(reg_slots);
        }

        self.pc = 0;
        self.position = position;
        self.current_checkpoint = 0;
        if !self.undo.is_empty() {
            self.undo.clear();
        }
        if !self.controls.is_empty() {
            self.controls.clear();
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn grow_stamps(&mut self, needed: usize) -> Result<(), ExecError> {
        self.stamps
            .try_reserve_exact(needed - self.stamps.len())
            .map_err(|_| ExecError::OutOfMemory)?;
        self.stamps.resize(needed, 0);
        Ok(())
    }

    #[inline]
    fn ensure_stamps(&mut self) -> Result<(), ExecError> {
        let needed = self.captures.len() + self.registers.len();
        if self.stamps.len() < needed {
            self.grow_stamps(needed)?;
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn allocate_checkpoint(&mut self) -> Result<u32, ExecError> {
        let checkpoint = self.next_checkpoint;
        if checkpoint == u32::MAX {
            return self.compact_checkpoints();
        }
        self.next_checkpoint = checkpoint + 1;
        Ok(checkpoint)
    }

    /// Reassign dense checkpoint IDs `1..=controls.len()` when the 32-bit
    /// monotonic counter saturates, preserving every undo entry's prior stamp.
    #[cold]
    #[inline(never)]
    fn compact_checkpoints(&mut self) -> Result<u32, ExecError> {
        let new_id = u32::try_from(self.controls.len() + 1).map_err(|_| ExecError::OutOfMemory)?;
        let next_checkpoint = new_id.checked_add(1).ok_or(ExecError::OutOfMemory)?;
        self.stamps.fill(0);
        let capture_slots = self.captures.len();
        let frame_count = self.controls.len();
        for index in 0..frame_count {
            let checkpoint = (index + 1) as u32;
            self.controls[index].checkpoint = checkpoint;
            let start = self.controls[index].undo_len;
            let end = self
                .controls
                .get(index + 1)
                .map_or(self.undo.len(), |next| next.undo_len);
            for entry in &mut self.undo[start..end] {
                let stamp_slot = match *entry {
                    Undo::Capture { slot, .. } => usize::from(slot),
                    Undo::Register { register, .. } => capture_slots + usize::from(register),
                };
                let previous_stamp = self.stamps[stamp_slot];
                match entry {
                    Undo::Capture { prev_stamp, .. } | Undo::Register { prev_stamp, .. } => {
                        *prev_stamp = previous_stamp;
                    }
                }
                self.stamps[stamp_slot] = checkpoint;
            }
        }
        self.next_checkpoint = next_checkpoint;
        Ok(new_id)
    }

    #[cold]
    #[inline(never)]
    fn grow_controls(&mut self) -> Result<(), ExecError> {
        self.controls
            .try_reserve(1)
            .map_err(|_| ExecError::OutOfMemory)
    }

    #[inline(always)]
    fn push_control(&mut self, kind: ControlKind, position: usize) -> Result<(), ExecError> {
        if self.current_checkpoint == 0 {
            self.ensure_stamps()?;
        }
        if self.controls.len() == self.controls.capacity() {
            self.grow_controls()?;
        }
        let checkpoint = self.allocate_checkpoint()?;
        self.controls.push(ControlFrame {
            kind,
            position,
            undo_len: self.undo.len(),
            checkpoint,
        });
        self.current_checkpoint = checkpoint;
        Ok(())
    }

    pub(crate) fn push_backtrack(&mut self, pc: usize) -> Result<(), ExecError> {
        self.push_control(ControlKind::Split { pc }, self.position)
    }

    pub(crate) fn push_repeat(
        &mut self,
        pc: usize,
        position: usize,
        limit: usize,
        greedy: bool,
    ) -> Result<(), ExecError> {
        self.push_control(ControlKind::Repeat { pc, limit, greedy }, position)
    }

    pub(crate) fn push_lookahead(
        &mut self,
        negative: bool,
        target: usize,
    ) -> Result<(), ExecError> {
        self.push_control(ControlKind::LookAhead { negative, target }, self.position)
    }

    #[inline]
    pub(crate) fn sync_current_checkpoint(&mut self) {
        self.current_checkpoint = self.controls.last().map_or(0, |frame| frame.checkpoint);
    }

    #[inline]
    pub(crate) fn rollback_to(&mut self, undo_len: usize) {
        let capture_slots = self.captures.len();
        while self.undo.len() > undo_len {
            match self.undo.pop().expect("undo length was checked") {
                Undo::Capture {
                    slot,
                    prev_stamp,
                    previous,
                } => {
                    let slot = usize::from(slot);
                    self.captures[slot] = previous;
                    self.stamps[slot] = prev_stamp;
                }
                Undo::Register {
                    register,
                    prev_stamp,
                    previous,
                } => {
                    let register = usize::from(register);
                    self.registers[register] = previous;
                    self.stamps[capture_slots + register] = prev_stamp;
                }
            }
        }
    }

    /// Restore the next viable control state after one matching branch fails.
    ///
    /// A failed positive lookahead propagates through its boundary. A failed
    /// negative lookahead succeeds at its continuation. Split frames resume
    /// their retained branch.
    fn restore_backtrack<T: Copy + Into<u16>, F: FnMut() -> Result<u32, ExecutionStop>>(
        &mut self,
        instructions: &[Instruction],
        input: &[T],
        unicode: bool,
        poller: &mut Poller<'_, F>,
    ) -> Result<bool, ExecutionStop> {
        loop {
            let Some(frame) = self.controls.pop() else {
                self.current_checkpoint = 0;
                return Ok(false);
            };
            self.rollback_to(frame.undo_len);
            self.position = frame.position;
            match frame.kind {
                ControlKind::Split { pc } => {
                    self.sync_current_checkpoint();
                    self.pc = pc;
                    return Ok(true);
                }
                ControlKind::Repeat {
                    pc,
                    limit,
                    greedy: true,
                } => {
                    self.pc = pc;
                    if self.position > limit {
                        let (_, previous) = read_previous_character(input, self.position, unicode)
                            .expect("repeat endpoint follows a character");
                        let checkpoint = self.allocate_checkpoint()?;
                        self.controls.push(ControlFrame {
                            position: previous,
                            checkpoint,
                            ..frame
                        });
                        self.current_checkpoint = checkpoint;
                    } else {
                        self.sync_current_checkpoint();
                    }
                    return Ok(true);
                }
                ControlKind::Repeat {
                    pc,
                    limit,
                    greedy: false,
                } => {
                    poller.step()?;
                    let Instruction::ClassRepeat(repeat) = &instructions[pc - 1] else {
                        unreachable!("repeat frame refers to its instruction")
                    };
                    let Some(next) = repeat_next(repeat, input, self.position, unicode) else {
                        continue;
                    };
                    self.position = next;
                    self.pc = pc;
                    if limit > 1 {
                        let checkpoint = self.allocate_checkpoint()?;
                        self.controls.push(ControlFrame {
                            kind: ControlKind::Repeat {
                                pc,
                                limit: if limit == usize::MAX {
                                    limit
                                } else {
                                    limit - 1
                                },
                                greedy: false,
                            },
                            position: next,
                            checkpoint,
                            ..frame
                        });
                        self.current_checkpoint = checkpoint;
                    } else {
                        self.sync_current_checkpoint();
                    }
                    return Ok(true);
                }
                ControlKind::LookAhead {
                    negative: false, ..
                } => {}
                ControlKind::LookAhead {
                    negative: true,
                    target,
                } => {
                    self.sync_current_checkpoint();
                    self.pc = target;
                    return Ok(true);
                }
            }
        }
    }

    pub(crate) fn finish_positive_lookahead(&mut self, pc: usize) -> Result<(), ExecError> {
        let Some(index) = self
            .controls
            .iter()
            .rposition(|frame| matches!(frame.kind, ControlKind::LookAhead { .. }))
        else {
            return Err(ProgramError::AssertionStructure { pc }.into());
        };
        let frame = self.controls[index];
        if !matches!(
            frame.kind,
            ControlKind::LookAhead {
                negative: false,
                target,
            } if target == pc + 1
        ) {
            return Err(ProgramError::AssertionStructure { pc }.into());
        }

        self.controls.truncate(index);
        self.position = frame.position;
        if let Some(outer) = self.controls.last() {
            // Internal alternatives can record the same location at several
            // nested checkpoints. Retain only the first old value for each
            // location not already recorded in the surviving outer checkpoint,
            // and transfer its stamp to that outer checkpoint.
            let outer_checkpoint = outer.checkpoint;
            self.current_checkpoint = outer_checkpoint;
            let capture_slots = self.captures.len();
            let old_len = self.undo.len();
            let mut write = frame.undo_len;
            for read in frame.undo_len..old_len {
                let entry = self.undo[read];
                let (stamp_slot, prev_stamp) = match entry {
                    Undo::Capture {
                        slot, prev_stamp, ..
                    } => (usize::from(slot), prev_stamp),
                    Undo::Register {
                        register,
                        prev_stamp,
                        ..
                    } => (capture_slots + usize::from(register), prev_stamp),
                };
                if self.stamps[stamp_slot] != outer_checkpoint {
                    debug_assert!(self.stamps[stamp_slot] >= frame.checkpoint);
                    debug_assert!(prev_stamp <= outer_checkpoint);
                    self.stamps[stamp_slot] = outer_checkpoint;
                    if prev_stamp != outer_checkpoint {
                        self.undo[write] = entry;
                        write += 1;
                    }
                }
            }
            self.undo.truncate(write);
        } else {
            // Captures retain their successful values. With no outer control
            // state, however, their undo records can no longer be observed;
            // existing stamps remain strictly below `next_checkpoint`.
            self.current_checkpoint = 0;
            self.undo.truncate(frame.undo_len);
        }
        Ok(())
    }

    pub(crate) fn reject_negative_lookahead(&mut self, pc: usize) -> Result<(), ExecError> {
        let Some(index) = self
            .controls
            .iter()
            .rposition(|frame| matches!(frame.kind, ControlKind::LookAhead { .. }))
        else {
            return Err(ProgramError::AssertionStructure { pc }.into());
        };
        let frame = self.controls[index];
        if !matches!(
            frame.kind,
            ControlKind::LookAhead {
                negative: true,
                target,
            } if target == pc + 1
        ) {
            return Err(ProgramError::AssertionStructure { pc }.into());
        }

        self.rollback_to(frame.undo_len);
        self.controls.truncate(index);
        self.sync_current_checkpoint();
        self.position = frame.position;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn grow_undo(&mut self) -> Result<(), ExecError> {
        self.undo.try_reserve(1).map_err(|_| ExecError::OutOfMemory)
    }

    #[inline(always)]
    pub(crate) fn set_capture(
        &mut self,
        slot: usize,
        value: Option<usize>,
    ) -> Result<(), ExecError> {
        let checkpoint = self.current_checkpoint;
        debug_assert_eq!(
            checkpoint,
            self.controls.last().map_or(0, |frame| frame.checkpoint)
        );
        if checkpoint != 0 && self.stamps[slot] != checkpoint {
            let previous = self.captures[slot];
            if previous == value {
                return Ok(());
            }
            if self.undo.len() == self.undo.capacity() {
                self.grow_undo()?;
            }
            let prev_stamp = self.stamps[slot];
            self.undo.push(Undo::Capture {
                slot: slot as u16,
                prev_stamp,
                previous,
            });
            self.stamps[slot] = checkpoint;
        }
        self.captures[slot] = value;
        Ok(())
    }

    #[inline(never)]
    fn record_register(
        &mut self,
        register: usize,
        stamp_slot: usize,
        checkpoint: u32,
    ) -> Result<(), ExecError> {
        debug_assert!(register <= usize::from(u8::MAX));
        self.undo
            .try_reserve(1)
            .map_err(|_| ExecError::OutOfMemory)?;
        let prev_stamp = self.stamps[stamp_slot];
        self.undo.push(Undo::Register {
            register: register as u8,
            prev_stamp,
            previous: self.registers[register],
        });
        self.stamps[stamp_slot] = checkpoint;
        Ok(())
    }

    #[inline]
    pub(crate) fn set_register(
        &mut self,
        register: usize,
        value: RegisterValue,
    ) -> Result<(), ExecError> {
        let checkpoint = self.current_checkpoint;
        debug_assert_eq!(
            checkpoint,
            self.controls.last().map_or(0, |frame| frame.checkpoint)
        );
        if checkpoint != 0 {
            let stamp_slot = self.captures.len() + register;
            if self.stamps[stamp_slot] != checkpoint {
                if self.registers[register] == value {
                    return Ok(());
                }
                self.record_register(register, stamp_slot, checkpoint)?;
            }
        }
        self.registers[register] = value;
        Ok(())
    }

    fn finish_match(&self) -> Result<RegExpMatch, ExecError> {
        let capture_count = self.captures.len() / 2;
        let mut captures = Vec::new();
        captures
            .try_reserve_exact(capture_count)
            .map_err(|_| ExecError::OutOfMemory)?;
        for capture in 0..capture_count {
            let start = self.captures[capture * 2];
            let end = self.captures[capture * 2 + 1];
            let range = match (start, end) {
                (None, None) => None,
                (Some(start), Some(end)) if start <= end => Some(start..end),
                _ => {
                    return Err(ProgramError::IncompleteCapture {
                        capture: capture as u8,
                    }
                    .into());
                }
            };
            captures.push(range);
        }
        Ok(RegExpMatch {
            captures: captures.into_boxed_slice(),
        })
    }
}

fn run_attempt<T: Copy + Into<u16>, F>(
    program: &CompiledRegExp,
    input: &[T],
    unicode: bool,
    poller: &mut Poller<'_, F>,
    state: &mut AttemptState,
) -> Result<Option<RegExpMatch>, ExecutionStop>
where
    F: FnMut() -> Result<u32, ExecutionStop>,
{
    let instructions = program.instructions();

    macro_rules! fail_branch {
        () => {{
            if state.restore_backtrack(instructions, input, unicode, poller)? {
                continue;
            }
            return Ok(None);
        }};
    }

    loop {
        poller.step()?;
        let instruction_pc = state.pc;
        let instruction = instructions
            .get(instruction_pc)
            .ok_or(ProgramError::ProgramCounter { pc: instruction_pc })?;
        state.pc += 1;

        match instruction {
            Instruction::Char { value, ignore_case } => {
                let Some((mut character, next)) = read_character(input, state.position, unicode)
                else {
                    fail_branch!();
                };
                if *ignore_case {
                    character = canonicalize(character, unicode);
                }
                if character != *value {
                    fail_branch!();
                }
                state.position = next;
            }
            Instruction::Dot => {
                let Some((character, next)) = read_character(input, state.position, unicode) else {
                    fail_branch!();
                };
                if is_line_terminator(character) {
                    fail_branch!();
                }
                state.position = next;
            }
            Instruction::Any => {
                let Some((_, next)) = read_character(input, state.position, unicode) else {
                    fail_branch!();
                };
                state.position = next;
            }
            Instruction::Space { inverted } => {
                let Some((character, next)) = read_character(input, state.position, unicode) else {
                    fail_branch!();
                };
                if is_space(character) == *inverted {
                    fail_branch!();
                }
                state.position = next;
            }
            Instruction::Range {
                ranges,
                inverted,
                ignore_case,
            } => {
                let Some((mut character, next)) = read_character(input, state.position, unicode)
                else {
                    fail_branch!();
                };
                if *ignore_case {
                    character = canonicalize(character, unicode);
                }
                let included = range_contains(ranges, character);
                if included == *inverted {
                    fail_branch!();
                }
                state.position = next;
            }
            Instruction::ClassRepeat(repeat) => {
                let mut count = 0u32;
                let mut failed = false;
                while count < repeat.minimum {
                    poller.step()?;
                    let Some(next) = repeat_next(repeat, input, state.position, unicode) else {
                        failed = true;
                        break;
                    };
                    state.position = next;
                    count += 1;
                }
                if failed {
                    fail_branch!();
                }
                let minimum_position = state.position;
                let remaining = repeat
                    .maximum
                    .map_or(usize::MAX, |maximum| (maximum - count) as usize);
                if repeat.greedy {
                    let mut optional = 0usize;
                    let mut previous = state.position;
                    while optional < remaining {
                        poller.step()?;
                        let Some(next) = repeat_next(repeat, input, state.position, unicode) else {
                            break;
                        };
                        previous = state.position;
                        state.position = next;
                        optional += 1;
                    }
                    if state.position != minimum_position {
                        state.push_repeat(state.pc, previous, minimum_position, true)?;
                    }
                } else if remaining != 0 {
                    state.push_repeat(state.pc, state.position, remaining, false)?;
                }
            }
            Instruction::LineStart { multiline } => {
                if state.position != 0
                    && (!*multiline
                        || previous_character(input, state.position, unicode)
                            .is_none_or(|character| !is_line_terminator(character)))
                {
                    fail_branch!();
                }
            }
            Instruction::LineEnd { multiline } => {
                if state.position != input.len()
                    && (!*multiline
                        || read_character(input, state.position, unicode)
                            .is_none_or(|(character, _)| !is_line_terminator(character)))
                {
                    fail_branch!();
                }
            }
            Instruction::WordBoundary {
                inverted,
                ignore_case,
            } => {
                let previous = previous_character(input, state.position, unicode)
                    .is_some_and(|character| is_word(character, *ignore_case && unicode));
                let current = read_character(input, state.position, unicode)
                    .is_some_and(|(character, _)| is_word(character, *ignore_case && unicode));
                let boundary = previous != current;
                if boundary == *inverted {
                    fail_branch!();
                }
            }
            Instruction::Prev => {
                let Some((_, previous)) = read_previous_character(input, state.position, unicode)
                else {
                    fail_branch!();
                };
                state.position = previous;
            }
            Instruction::BackReference {
                captures,
                ignore_case,
            } => {
                let participating = captures.iter().find_map(|capture| {
                    let capture = usize::from(*capture);
                    match (state.captures[capture * 2], state.captures[capture * 2 + 1]) {
                        (Some(start), Some(end)) => Some((start, end)),
                        _ => None,
                    }
                });
                if let Some((start, end)) = participating {
                    let Some(position) = match_back_reference(
                        input,
                        start,
                        end,
                        state.position,
                        unicode,
                        *ignore_case,
                    ) else {
                        fail_branch!();
                    };
                    state.position = position;
                }
            }
            Instruction::BackwardBackReference {
                captures,
                ignore_case,
            } => {
                let participating = captures.iter().find_map(|capture| {
                    let capture = usize::from(*capture);
                    match (state.captures[capture * 2], state.captures[capture * 2 + 1]) {
                        (Some(start), Some(end)) => Some((start, end)),
                        _ => None,
                    }
                });
                if let Some((start, end)) = participating {
                    let Some(position) = match_backward_back_reference(
                        input,
                        start,
                        end,
                        state.position,
                        unicode,
                        *ignore_case,
                    ) else {
                        fail_branch!();
                    };
                    state.position = position;
                }
            }
            Instruction::LookAhead { negative, target } => {
                state.push_lookahead(*negative, *target)?;
            }
            Instruction::LookAheadEnd { negative: false } => {
                state.finish_positive_lookahead(instruction_pc)?;
            }
            Instruction::LookAheadEnd { negative: true } => {
                state.reject_negative_lookahead(instruction_pc)?;
                fail_branch!();
            }
            Instruction::Jump { target } => state.pc = *target,
            Instruction::Split { first, second } => {
                state.push_backtrack(*second)?;
                state.pc = *first;
            }
            Instruction::Match => {
                return state.finish_match().map(Some).map_err(ExecutionStop::Error);
            }
            Instruction::SaveStart { capture } => {
                state.set_capture(usize::from(*capture) * 2, Some(state.position))?;
            }
            Instruction::SaveEnd { capture } => {
                state.set_capture(usize::from(*capture) * 2 + 1, Some(state.position))?;
            }
            Instruction::ResetCaptures { from, to } => {
                for capture in *from..=*to {
                    let start = usize::from(capture) * 2;
                    if state.captures[start].is_some() {
                        state.set_capture(start, None)?;
                    }
                    if state.captures[start + 1].is_some() {
                        state.set_capture(start + 1, None)?;
                    }
                }
            }
            Instruction::SetRegister { register, value } => {
                state.set_register(usize::from(*register), RegisterValue::Counter(*value))?;
            }
            Instruction::Loop { register, target } => {
                let register_index = usize::from(*register);
                let RegisterValue::Counter(value) = state.registers[register_index] else {
                    return Err(ProgramError::CounterRegisterExpected {
                        pc: instruction_pc,
                        register: *register,
                    }
                    .into());
                };
                let value = value.wrapping_sub(1);
                state.set_register(register_index, RegisterValue::Counter(value))?;
                if value != 0 {
                    state.pc = *target;
                }
            }
            Instruction::SavePosition { register } => {
                state.set_register(
                    usize::from(*register),
                    RegisterValue::Position(state.position),
                )?;
            }
            Instruction::CheckAdvance { register } => {
                let register_index = usize::from(*register);
                let RegisterValue::Position(position) = state.registers[register_index] else {
                    return Err(ProgramError::PositionRegisterExpected {
                        pc: instruction_pc,
                        register: *register,
                    }
                    .into());
                };
                if position == state.position {
                    fail_branch!();
                }
            }
        }
    }
}

pub(crate) fn normalize_start<T: Copy + Into<u16>>(
    input: &[T],
    start: usize,
    unicode: bool,
) -> usize {
    if unicode
        && start > 0
        && start < input.len()
        && is_low_surrogate(input[start].into())
        && is_high_surrogate(input[start - 1].into())
    {
        start - 1
    } else {
        start
    }
}

pub(crate) fn advance_string_index<T: Copy + Into<u16>>(
    input: &[T],
    position: usize,
    unicode: bool,
) -> usize {
    read_character(input, position, unicode).map_or(input.len(), |(_, next)| next)
}

pub(crate) fn read_character<T: Copy + Into<u16>>(
    input: &[T],
    position: usize,
    unicode: bool,
) -> Option<(u32, usize)> {
    let first: u16 = (*input.get(position)?).into();
    if unicode
        && is_high_surrogate(first)
        && let Some(second) = input.get(position + 1).copied().map(Into::into)
        && is_low_surrogate(second)
    {
        let code_point =
            0x1_0000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(second) - 0xdc00);
        return Some((code_point, position + 2));
    }
    Some((u32::from(first), position + 1))
}

pub(crate) fn match_back_reference<T: Copy + Into<u16>>(
    input: &[T],
    capture_start: usize,
    capture_end: usize,
    input_start: usize,
    unicode: bool,
    ignore_case: bool,
) -> Option<usize> {
    let capture_input = input.get(..capture_end)?;
    let mut capture_position = capture_start;
    let mut input_position = input_start;
    while capture_position < capture_end {
        let (mut captured, next_capture) =
            read_character(capture_input, capture_position, unicode)?;
        let (mut current, next_input) = read_character(input, input_position, unicode)?;
        if ignore_case {
            captured = canonicalize(captured, unicode);
            current = canonicalize(current, unicode);
        }
        if captured != current {
            return None;
        }
        capture_position = next_capture;
        input_position = next_input;
    }
    Some(input_position)
}

pub(crate) fn match_backward_back_reference<T: Copy + Into<u16>>(
    input: &[T],
    capture_start: usize,
    capture_end: usize,
    input_end: usize,
    unicode: bool,
    ignore_case: bool,
) -> Option<usize> {
    let mut capture_position = capture_end;
    let mut input_position = input_end;
    while capture_position > capture_start {
        let (mut captured, previous_capture) =
            read_previous_character_bounded(input, capture_position, capture_start, unicode)?;
        let (mut current, previous_input) =
            read_previous_character_bounded(input, input_position, 0, unicode)?;
        if ignore_case {
            captured = canonicalize(captured, unicode);
            current = canonicalize(current, unicode);
        }
        if captured != current {
            return None;
        }
        capture_position = previous_capture;
        input_position = previous_input;
    }
    (capture_position == capture_start).then_some(input_position)
}

pub(crate) fn previous_character<T: Copy + Into<u16>>(
    input: &[T],
    position: usize,
    unicode: bool,
) -> Option<u32> {
    read_previous_character(input, position, unicode).map(|(character, _)| character)
}

pub(crate) fn read_previous_character<T: Copy + Into<u16>>(
    input: &[T],
    position: usize,
    unicode: bool,
) -> Option<(u32, usize)> {
    read_previous_character_bounded(input, position, 0, unicode)
}

fn read_previous_character_bounded<T: Copy + Into<u16>>(
    input: &[T],
    position: usize,
    lower_bound: usize,
    unicode: bool,
) -> Option<(u32, usize)> {
    if position <= lower_bound {
        return None;
    }
    let last: u16 = (*input.get(position.checked_sub(1)?)?).into();
    if unicode && is_low_surrogate(last) && position >= lower_bound.saturating_add(2) {
        let first: u16 = input[position - 2].into();
        if is_high_surrogate(first) {
            return Some((
                0x1_0000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(last) - 0xdc00),
                position - 2,
            ));
        }
    }
    Some((u32::from(last), position - 1))
}

const fn is_high_surrogate(unit: u16) -> bool {
    unit >= 0xd800 && unit <= 0xdbff
}

const fn is_low_surrogate(unit: u16) -> bool {
    unit >= 0xdc00 && unit <= 0xdfff
}

pub(crate) const fn is_line_terminator(character: u32) -> bool {
    matches!(character, 0x000a | 0x000d | 0x2028 | 0x2029)
}

pub(crate) const fn is_space(character: u32) -> bool {
    matches!(
        character,
        0x0009..=0x000d
            | 0x0020
            | 0x00a0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
            | 0xfeff
    )
}

pub(crate) fn is_word(character: u32, ignore_case: bool) -> bool {
    character == u32::from(b'_')
        || character >= u32::from(b'0') && character <= u32::from(b'9')
        || character >= u32::from(b'A') && character <= u32::from(b'Z')
        || character >= u32::from(b'a') && character <= u32::from(b'z')
        || ignore_case && matches!(character, 0x017f | 0x212a)
}

pub(crate) fn range_contains(ranges: &[CharacterRange], character: u32) -> bool {
    let candidate = ranges.partition_point(|range| range.start <= character);
    candidate
        .checked_sub(1)
        .and_then(|index| ranges.get(index))
        .is_some_and(|range| character <= range.end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, vec};

    fn program(
        flags: RegExpFlags,
        capture_count: u8,
        register_count: u8,
        instructions: Vec<Instruction>,
    ) -> CompiledRegExp {
        CompiledRegExp::from_parts(flags, capture_count, register_count, instructions)
    }

    fn captured(flags: RegExpFlags, body: Vec<Instruction>) -> CompiledRegExp {
        let mut instructions = Vec::with_capacity(body.len() + 3);
        instructions.push(Instruction::SaveStart { capture: 0 });
        instructions.extend(body);
        instructions.push(Instruction::SaveEnd { capture: 0 });
        instructions.push(Instruction::Match);
        program(flags, 1, 0, instructions)
    }

    fn units(value: &str) -> Vec<u16> {
        value.encode_utf16().collect()
    }

    #[test]
    fn search_plan_agrees_with_unfiltered_execution() {
        for pattern in [
            "abc",
            "(a)b",
            "^ab",
            "\\bab",
            "é",
            "a?b",
            "a|b",
            "(?=a)a",
            "",
            "😀a",
            "\\ud800",
            "(a)\\1",
            "[a-z]+END",
            "a{0,3}bc",
            ".*abc",
            "(?:ab|cd)ef",
            "a*b",
            "(?<=x)ab",
            "(?<!a)b",
            "(?=ab)ab",
            "(a|ab)+b",
            "(?i:a)b",
            "(?-i:a)b",
            "(?m:^a)b",
            "(?:^a|^b)",
            "(?:a?|b)c",
            "[A-Z]+",
            "[^a]+b",
            "(a)?\\1b",
            "[\\uD800-\\uDFFF]+a",
            "\\uD800a",
            "a\\uDC00",
            "[a-z]{0}b",
            "a{257}",
        ] {
            for flags in ["", "u", "y", "i", "m"] {
                let filtered = compile(pattern, flags);
                let plain = program(
                    filtered.flags(),
                    filtered.capture_count(),
                    filtered.register_count(),
                    filtered.instructions().to_vec(),
                );
                for text in [
                    "", "abc", "zzzabc", "baab", "\né", "😀abc", "a\nab", "END", "abcEND",
                    "xyzEND", "KaſAb", "xabab", "cddef",
                ] {
                    let input = units(text);
                    for start in 0..=input.len() {
                        assert_eq!(
                            execute(&ScratchCache::new(), &filtered, &input, start),
                            execute(&ScratchCache::new(), &plain, &input, start),
                            "{pattern:?}/{flags} {text:?} @{start}"
                        );
                    }
                }
                for input in [
                    vec![0xd800, 0xdc00, 0x61],
                    vec![0xd800, 0x61, 0xdc00],
                    vec![0x61, 0xd800, 0xdc00],
                    vec![0xdc00, 0xd800],
                ] {
                    for start in 0..=input.len() {
                        assert_eq!(
                            execute(&ScratchCache::new(), &filtered, &input, start),
                            execute(&ScratchCache::new(), &plain, &input, start),
                            "{pattern:?}/{flags} {input:?} @{start}"
                        );
                    }
                }
                for bytes in [&b""[..], &b"zzzabc"[..], &[0xe9, b'a'][..]] {
                    for start in 0..=bytes.len() {
                        assert_eq!(
                            execute_latin1_with_interrupt(
                                &ScratchCache::new(),
                                &filtered,
                                bytes,
                                start,
                                || false
                            ),
                            execute_latin1_with_interrupt(
                                &ScratchCache::new(),
                                &plain,
                                bytes,
                                start,
                                || false
                            )
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn required_literal_retains_its_prefix_and_unicode_sets_alternatives() {
        for (pattern, flags, text, expected) in [
            ("[a-z]{2,4}END", "", "012abcEND", Some(3..9)),
            ("[a-z]*END", "", "012abcEND", Some(3..9)),
            ("a?END", "y", "aEND", Some(0..4)),
            ("[\\q{ab|}]c", "v", "abc", Some(0..3)),
            ("[\\q{ab|}]c", "v", "c", Some(0..1)),
            ("[\\q{😀|ab}]c", "v", "😀c", Some(0..3)),
        ] {
            let filtered = compile(pattern, flags);
            let plain = program(
                filtered.flags(),
                filtered.capture_count(),
                filtered.register_count(),
                filtered.instructions().to_vec(),
            );
            let input = units(text);
            assert_eq!(
                execute(&ScratchCache::new(), &filtered, &input, 0),
                execute(&ScratchCache::new(), &plain, &input, 0)
            );
            assert_eq!(
                execute(&ScratchCache::new(), &filtered, &input, 0)
                    .unwrap()
                    .and_then(|m| m.capture(0).cloned()),
                expected
            );
        }
    }

    #[test]
    fn fixed_start_rejections_do_not_search_the_remaining_input() {
        let mut input = vec![u16::from(b'x'); 30_000];
        input[0] = u16::from(b'a');
        input.extend(units("abcEND"));
        let latin1: Vec<u8> = input.iter().map(|unit| *unit as u8).collect();
        for (pattern, flags) in [
            ("abc", "y"),
            ("(abc)", "y"),
            ("[ab]+END", "y"),
            ("^abc", ""),
            ("^a.*END", ""),
            ("^(?:a|b)cEND", ""),
        ] {
            // ^a.*END must inspect its suffix; use a first-character miss for
            // that case. The others accept the first character, then reject.
            let start = usize::from(pattern == "^a.*END");
            let compiled = compile(pattern, flags);
            assert_eq!(
                execute_with_interrupt(&ScratchCache::new(), &compiled, &input[start..], 0, || {
                    panic!("{pattern}/{flags} searched past its only start")
                }),
                Ok(None)
            );
            assert_eq!(
                execute_latin1_with_interrupt(
                    &ScratchCache::new(),
                    &compiled,
                    &latin1[start..],
                    0,
                    || { panic!("Latin-1 {pattern}/{flags} searched past its only start") }
                ),
                Ok(None)
            );
        }
        // lastIndex may be nonzero, and the first-character test alone is not
        // sufficient: the literal still differs at its second character.
        for flags in ["y", "uy"] {
            let compiled = compile("abc", flags);
            let mut input = units("xa");
            input.extend(core::iter::repeat_n(u16::from(b'x'), 30_000));
            input.extend(units("abc"));
            assert_eq!(
                execute_with_interrupt(&ScratchCache::new(), &compiled, &input, 1, || {
                    panic!("sticky literal searched beyond lastIndex")
                }),
                Ok(None)
            );
        }
    }

    #[test]
    fn fixed_start_prefilter_still_cuts_off_expensive_failures() {
        let input = vec![u16::from(b'a'); 30];
        for (pattern, flags) in [("^(a+)+END$", ""), ("(a+)+END$", "y")] {
            let compiled = compile(pattern, flags);
            let mut polls = 0;
            // Keep this test bounded even if deferred rejection is removed:
            // a missing literal must reject before exponential backtracking
            // exhausts the interrupt allowance.
            assert_eq!(
                execute_with_interrupt(&ScratchCache::new(), &compiled, &input, 0, || {
                    polls += 1;
                    polls > 2
                }),
                Ok(None),
                "{pattern}/{flags} exhausted its backtracking allowance"
            );
        }
    }

    #[test]
    fn deferred_prefilter_resumes_captures_and_polls_during_its_scan() {
        let input = units(&format!("{}END", "a".repeat(300)));
        let latin1: Vec<u8> = input.iter().map(|unit| *unit as u8).collect();
        for (pattern, flags) in [
            ("^([ab]+)(END)$", ""),
            ("([ab]+)(END)$", "y"),
            ("([ab]+)(END)$", "uy"),
            ("^([ab]{200,400})(END)$", ""),
            ("^((a|aa)+)(END)$", ""),
        ] {
            let compiled = compile(pattern, flags);
            let original = crate::compiler::compile_unoptimized(&units(pattern), &units(flags));
            let expected = execute(&ScratchCache::new(), &original, &input, 0).unwrap();
            assert!(expected.is_some());
            assert_eq!(
                execute(&ScratchCache::new(), &compiled, &input, 0).unwrap(),
                expected
            );
            assert_eq!(
                execute_latin1_with_interrupt(&ScratchCache::new(), &compiled, &latin1, 0, || {
                    false
                })
                .unwrap(),
                expected
            );
        }

        let compiled = compile("^([ab]+)(END)$", "");
        let long = units(&format!("{}END", "a".repeat(30_000)));
        assert_eq!(
            execute_with_interrupt(&ScratchCache::new(), &compiled, &long, 0, || true),
            Err(ExecError::Interrupted)
        );
        // Interruption during the proof must release and clear its lease.
        assert_eq!(
            execute(&ScratchCache::new(), &compiled, &input, 0)
                .unwrap()
                .unwrap()
                .capture(1),
            Some(&(0..300))
        );
    }

    #[test]
    fn fused_repetitions_agree_with_the_original_instruction_path() {
        for pattern in [
            "[ab]*b",
            "[ab]*?b",
            "[ab]+b",
            "[ab]+?b",
            "[ab]{2,4}b",
            "[ab]{2,4}?b",
            "[ab]{3}b",
            "[ab]{0,2}b",
            "[ab]{0,2}?b",
            "[ab]{2,}b",
            "[ab]{2,}?b",
            "([ab]+)([ab]*)",
            "([ab]+?)([ab]*)",
            "(?:([ab]+)|[ab]+)b",
            "([ab]+)?\\1",
            "(?=([ab]+))[ab]*b",
            "(?![ab]+b)[ab]*",
            "(?<=([ab]+))[ab]+",
            "([ab]+a)*",
            "([ab]*?b)*",
            "[^a]+a",
            "[a-z]+",
            "[\\s\\S]*b",
            "^([ab]+)$",
            "(?i:[a-z]+)(?-i:[ab]*)",
            "[\\uD800-\\uDFFF]+a",
            "[😀a]+b",
            "[😀a]+?b",
        ] {
            for flags in ["", "u", "y", "i", "iu", "m", "v"] {
                let optimized = compile(pattern, flags);
                let original = crate::compiler::compile_unoptimized(&units(pattern), &units(flags));
                assert!(
                    optimized
                        .instructions()
                        .iter()
                        .any(|i| matches!(i, Instruction::ClassRepeat(_)))
                );
                let alphabet = [0x61u16, 0x62, 0x78, 0x0a, 0x212a, 0x17f, 0xd83d, 0xde00];
                let mut seed = 17u32;
                for index in 0..120 {
                    let mut input = Vec::new();
                    for _ in 0..index % 8 {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        input.push(alphabet[(seed >> 16) as usize % alphabet.len()]);
                    }
                    for start in 0..=input.len() {
                        assert_eq!(
                            execute(&ScratchCache::new(), &optimized, &input, start),
                            execute(&ScratchCache::new(), &original, &input, start),
                            "{pattern}/{flags} {input:?} @{start}"
                        );
                    }
                }
                for input in [&b""[..], &b"aaaaab"[..], &b"abbabba"[..], &b"xab\nab"[..]] {
                    for start in 0..=input.len() {
                        assert_eq!(
                            execute_latin1_with_interrupt(
                                &ScratchCache::new(),
                                &optimized,
                                input,
                                start,
                                || false
                            ),
                            execute_latin1_with_interrupt(
                                &ScratchCache::new(),
                                &original,
                                input,
                                start,
                                || false
                            ),
                            "{pattern}/{flags} {input:?} @{start}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn repeated_scans_poll_and_lazy_empty_matches_do_not_scan_ahead() {
        let input = vec![u16::from(b'a'); 30_000];
        for pattern in ["[a-z]+$", "[a-z]{20000}", "[a-z]*?b"] {
            // A required literal could reject before reaching repetition, so
            // remove just the search plan for this interruption test.
            let compiled = compile(pattern, "");
            let unfiltered = program(
                compiled.flags(),
                compiled.capture_count(),
                compiled.register_count(),
                compiled.instructions().to_vec(),
            );
            assert_eq!(
                execute_with_interrupt(&ScratchCache::new(), &unfiltered, &input, 0, || true),
                Err(ExecError::Interrupted)
            );
        }
        let lazy = compile("[a-z]*?", "");
        assert_eq!(
            execute_with_interrupt(&ScratchCache::new(), &lazy, &input, 0, || panic!(
                "empty lazy match scanned input"
            ))
            .unwrap()
            .unwrap()
            .capture(0),
            Some(&(0..0))
        );
    }

    #[test]
    fn scratch_is_reentrant_cleared_after_errors_and_bounded() {
        let cache = ScratchCache::new();
        let outer = compile("([a-z]+)$", "");
        let inner = compile("(b)+", "");
        let input = vec![u16::from(b'a'); 30_000];
        let mut called = false;
        assert!(
            execute_with_interrupt(&cache, &outer, &input, 0, || {
                called = true;
                assert_eq!(
                    execute(&cache, &inner, &units("bb"), 0)
                        .unwrap()
                        .unwrap()
                        .capture(1),
                    Some(&(1..2))
                );
                false
            })
            .unwrap()
            .is_some()
        );
        assert!(called);
        assert_eq!(
            execute_with_interrupt(&cache, &outer, &input, 0, || true),
            Err(ExecError::Interrupted)
        );
        assert_eq!(
            execute(&cache, &inner, &units("b"), 0)
                .unwrap()
                .unwrap()
                .capture(1),
            Some(&(0..1))
        );
        {
            let spare = cache.spare.borrow();
            let state = spare.as_ref().unwrap();
            assert!(state.captures.iter().all(Option::is_none));
            assert!(state.controls.is_empty() && state.undo.is_empty());
        }
        let mut large = Scratch::acquire(&cache, 1, 0, 0).unwrap();
        large
            .state
            .controls
            .reserve(MAX_SCRATCH_BYTES / size_of::<ControlFrame>() + 1);
        drop(large);
        assert!(cache.spare.borrow().is_none());
    }

    #[test]
    fn scratch_cache_reuses_all_buffers_and_keeps_the_first_spare() {
        let cache = ScratchCache::new();
        let mut outer = cache.take().unwrap_or_default();
        outer.prepare(2, 1, 0).unwrap();
        let mut inner = cache.take().unwrap_or_default();
        inner.prepare(1, 1, 0).unwrap();
        inner.push_backtrack(0).unwrap();
        inner.set_capture(0, Some(1)).unwrap();
        let buffers = (
            inner.captures.as_ptr(),
            inner.registers.as_ptr(),
            inner.stamps.as_ptr(),
            inner.undo.as_ptr(),
            inner.controls.as_ptr(),
        );
        assert!(ScratchCache::prepare_return(&mut inner));
        cache.put_prepared(&mut inner);
        assert!(ScratchCache::prepare_return(&mut outer));
        cache.put_prepared(&mut outer);
        let mut reused = cache.take().unwrap();
        reused.prepare(1, 1, 0).unwrap();
        assert_eq!(
            (
                reused.captures.as_ptr(),
                reused.registers.as_ptr(),
                reused.stamps.as_ptr(),
                reused.undo.as_ptr(),
                reused.controls.as_ptr(),
            ),
            buffers,
        );
    }

    #[test]
    fn first_unit_filter_polls_while_skipping_failed_candidates() {
        let program = compile("z", "u");
        assert!(program.search().first.contains(u16::from(b'z')));
        assert_eq!(
            execute_with_interrupt(
                &ScratchCache::new(),
                &program,
                &vec![u16::from(b'a'); 30_000],
                0,
                || true
            ),
            Err(ExecError::Interrupted)
        );
    }

    #[test]
    fn literal_scans_keep_the_interrupt_budget_at_chunk_boundaries() {
        let compiled = compile("abc", "u");
        for prefix in [0, 9_997, 9_998, 9_999, 10_000, 10_001, 20_000] {
            let mut input = vec![u16::from(b'x'); prefix];
            input.extend(units("abc"));
            let mut polls = 0;
            let result = execute_with_interrupt(&ScratchCache::new(), &compiled, &input, 0, || {
                polls += 1;
                false
            })
            .unwrap()
            .unwrap();
            assert_eq!(result.capture(0), Some(&(prefix..prefix + 3)));
            assert_eq!(polls, (prefix + 3) / INTERRUPT_POLL_INTERVAL as usize);
            let latin1: Vec<u8> = input.iter().map(|unit| *unit as u8).collect();
            assert_eq!(
                execute_latin1_with_interrupt(&ScratchCache::new(), &compiled, &latin1, 0, || {
                    false
                })
                .unwrap(),
                Some(result)
            );
            if prefix + 3 >= INTERRUPT_POLL_INTERVAL as usize {
                assert_eq!(
                    execute_with_interrupt(&ScratchCache::new(), &compiled, &input, 0, || true),
                    Err(ExecError::Interrupted)
                );
            }
        }
    }

    #[test]
    fn normalized_range_lookup_uses_the_preceding_interval() {
        let ranges = [
            CharacterRange::new(0x0010, 0x001f),
            CharacterRange::new(0x0100, 0x01ff),
            CharacterRange::new(0x1_0000, 0x10_ffff),
        ];
        for (character, expected) in [
            (0x000f, false),
            (0x0010, true),
            (0x001f, true),
            (0x0020, false),
            (0x00ff, false),
            (0x0100, true),
            (0x01ff, true),
            (0x0200, false),
            (0xffff, false),
            (0x1_0000, true),
            (0x10_ffff, true),
        ] {
            assert_eq!(range_contains(&ranges, character), expected);
        }
        assert!(!range_contains(&[], 0));
    }

    #[test]
    fn latin1_leaf_execution_matches_utf16_across_candidates_and_backtracking() {
        for (pattern, flags, bytes) in [
            ("(?<a>a+)(b)?", "dg", &b"zzzaaab"[..]),
            ("(a|ab)+c", "", &b"zzabababc"[..]),
            ("(?<=a)b", "u", &b"zzab"[..]),
            ("(a+)\\1", "i", &b"zzaAaA"[..]),
            (".", "u", &[0xff, 0x80][..]),
        ] {
            let program = compile(pattern, flags);
            let wide = bytes.iter().copied().map(u16::from).collect::<Vec<_>>();
            for start in 0..=bytes.len() {
                assert_eq!(
                    execute_latin1_with_interrupt(
                        &ScratchCache::new(),
                        &program,
                        bytes,
                        start,
                        || false
                    ),
                    execute(&ScratchCache::new(), &program, &wide, start)
                );
            }
        }
    }

    #[test]
    fn failed_candidate_resets_state_without_discarding_capacity() {
        let mut state = AttemptState::new(2, 1, 0).unwrap();
        state.captures[0] = Some(42);
        state.push_backtrack(7).unwrap();
        let capacities = (
            state.captures.capacity(),
            state.registers.capacity(),
            state.controls.capacity(),
        );
        state.reset(9);
        assert_eq!(state.position, 9);
        assert!(state.captures.iter().all(Option::is_none));
        assert!(state.controls.is_empty());
        assert_eq!(
            capacities,
            (
                state.captures.capacity(),
                state.registers.capacity(),
                state.controls.capacity()
            )
        );
    }

    fn compile(pattern: &str, flags: &str) -> CompiledRegExp {
        super::super::compiler::compile_units(&units(pattern), &units(flags)).unwrap()
    }

    fn complete_range(result: Option<RegExpMatch>) -> Option<Range<usize>> {
        result.and_then(|result| result.capture(0).cloned())
    }

    #[test]
    fn leftmost_search_and_sticky_start_follow_flags() {
        let body = vec![
            Instruction::Char {
                value: u32::from(b'a'),
                ignore_case: false,
            },
            Instruction::Char {
                value: u32::from(b'b'),
                ignore_case: false,
            },
        ];
        let input = units("zzababa");
        assert_eq!(
            complete_range(
                execute(
                    &ScratchCache::new(),
                    &captured(RegExpFlags::EMPTY, body.clone()),
                    &input,
                    0
                )
                .unwrap()
            ),
            Some(2..4)
        );
        assert_eq!(
            execute(
                &ScratchCache::new(),
                &captured(RegExpFlags::STICKY, body.clone()),
                &input,
                0
            )
            .unwrap(),
            None
        );
        assert_eq!(
            complete_range(
                execute(
                    &ScratchCache::new(),
                    &captured(RegExpFlags::STICKY, body),
                    &input,
                    2
                )
                .unwrap()
            ),
            Some(2..4)
        );
    }

    #[test]
    fn split_branch_order_encodes_greedy_and_lazy_quantifiers() {
        let greedy = program(
            RegExpFlags::STICKY,
            1,
            0,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::Split {
                    first: 3,
                    second: 5,
                },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::Jump { target: 2 },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        let lazy = program(
            RegExpFlags::STICKY,
            1,
            0,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::Split {
                    first: 5,
                    second: 3,
                },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::Jump { target: 2 },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        let input = units("aaab");
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &greedy, &input, 0).unwrap()),
            Some(0..3)
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &lazy, &input, 0).unwrap()),
            Some(0..1)
        );
    }

    #[test]
    fn failed_branches_roll_back_capture_boundaries() {
        let regexp = program(
            RegExpFlags::STICKY,
            2,
            0,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::Split {
                    first: 2,
                    second: 7,
                },
                Instruction::SaveStart { capture: 1 },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 1 },
                Instruction::Char {
                    value: u32::from(b'x'),
                    ignore_case: false,
                },
                Instruction::Match,
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::Char {
                    value: u32::from(b'b'),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        let result = execute(&ScratchCache::new(), &regexp, &units("ab"), 0)
            .unwrap()
            .unwrap();
        assert_eq!(result.capture(0), Some(&(0..2)));
        assert_eq!(result.capture(1), None);
    }

    #[test]
    fn anchors_dotall_and_multiline_use_quickjs_line_terminators() {
        let multiline = captured(
            RegExpFlags::EMPTY,
            vec![
                Instruction::LineStart { multiline: true },
                Instruction::Char {
                    value: u32::from(b'b'),
                    ignore_case: false,
                },
                Instruction::LineEnd { multiline: true },
            ],
        );
        assert_eq!(
            complete_range(
                execute(&ScratchCache::new(), &multiline, &units("a\nb\r\nc"), 0).unwrap()
            ),
            Some(2..3)
        );

        let newline = [u16::from(b'\n')];
        assert_eq!(
            execute(
                &ScratchCache::new(),
                &captured(RegExpFlags::EMPTY, vec![Instruction::Dot]),
                &newline,
                0,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            complete_range(
                execute(
                    &ScratchCache::new(),
                    &captured(RegExpFlags::EMPTY, vec![Instruction::Any]),
                    &newline,
                    0,
                )
                .unwrap()
            ),
            Some(0..1)
        );
    }

    #[test]
    fn ranges_space_and_word_boundary_cover_typed_character_ops() {
        let class = captured(
            RegExpFlags::EMPTY,
            vec![Instruction::Range {
                ranges: vec![CharacterRange::new(u32::from(b'0'), u32::from(b'9'))]
                    .into_boxed_slice(),
                inverted: false,
                ignore_case: false,
            }],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &class, &units("xx5"), 0).unwrap()),
            Some(2..3)
        );

        let space = captured(
            RegExpFlags::EMPTY,
            vec![Instruction::Space { inverted: false }],
        );
        assert_eq!(
            complete_range(
                execute(&ScratchCache::new(), &space, &[u16::from(b'x'), 0x00a0], 0).unwrap()
            ),
            Some(1..2)
        );

        let word = captured(
            RegExpFlags::UNICODE,
            vec![
                Instruction::WordBoundary {
                    inverted: false,
                    ignore_case: true,
                },
                Instruction::Any,
            ],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &word, &[0x212a], 0).unwrap()),
            Some(0..1)
        );

        let legacy_word = captured(
            RegExpFlags::EMPTY,
            vec![
                Instruction::WordBoundary {
                    inverted: false,
                    ignore_case: true,
                },
                Instruction::Any,
            ],
        );
        assert_eq!(
            execute(&ScratchCache::new(), &legacy_word, &[0x017f], 0).unwrap(),
            None
        );
    }

    #[test]
    fn unicode_mode_normalizes_and_consumes_utf16_surrogate_pairs() {
        let smile = [0xd83d, 0xde00];
        let literal = captured(
            RegExpFlags::UNICODE,
            vec![Instruction::Char {
                value: 0x1f600,
                ignore_case: false,
            }],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &literal, &smile, 1).unwrap()),
            Some(0..2)
        );

        let unicode_any = captured(RegExpFlags::UNICODE, vec![Instruction::Any]);
        let code_unit_any = captured(RegExpFlags::EMPTY, vec![Instruction::Any]);
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &unicode_any, &smile, 0).unwrap()),
            Some(0..2)
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &code_unit_any, &smile, 0).unwrap()),
            Some(0..1)
        );

        let kelvin = captured(
            RegExpFlags::UNICODE,
            vec![Instruction::Char {
                value: u32::from(b'k'),
                ignore_case: true,
            }],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &kelvin, &[0x212a], 0).unwrap()),
            Some(0..1)
        );
    }

    #[test]
    fn registers_loop_and_check_advance_follow_typed_state() {
        let exact_three = program(
            RegExpFlags::STICKY,
            1,
            1,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::SetRegister {
                    register: 0,
                    value: 3,
                },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::Loop {
                    register: 0,
                    target: 2,
                },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &exact_three, &units("aaab"), 0).unwrap()),
            Some(0..3)
        );

        let advances = program(
            RegExpFlags::STICKY,
            1,
            1,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::SavePosition { register: 0 },
                Instruction::Any,
                Instruction::CheckAdvance { register: 0 },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &advances, &units("x"), 0).unwrap()),
            Some(0..1)
        );
    }

    #[test]
    fn interrupt_hook_stops_non_recursive_control_flow() {
        let looping = program(
            RegExpFlags::STICKY,
            1,
            0,
            vec![Instruction::Jump { target: 0 }],
        );
        let mut polls = 0;
        let error = execute_with_interrupt(&ScratchCache::new(), &looping, &[], 0, || {
            polls += 1;
            true
        })
        .unwrap_err();
        assert_eq!(error, ExecError::Interrupted);
        assert_eq!(polls, 1);
    }

    #[test]
    fn malformed_programs_fail_closed() {
        let invalid = program(
            RegExpFlags::EMPTY,
            1,
            0,
            vec![Instruction::Jump { target: 4 }],
        );
        assert_eq!(
            execute(&ScratchCache::new(), &invalid, &[], 0),
            Err(ExecError::InvalidProgram(ProgramError::BranchTarget {
                pc: 0,
                target: 4,
            }))
        );

        let empty_back_reference = program(
            RegExpFlags::EMPTY,
            1,
            0,
            vec![Instruction::BackReference {
                captures: Box::new([]),
                ignore_case: false,
            }],
        );
        assert_eq!(
            execute(&ScratchCache::new(), &empty_back_reference, &[], 0),
            Err(ExecError::InvalidProgram(
                ProgramError::EmptyBackReference { pc: 0 }
            ))
        );
        let empty_backward_reference = program(
            RegExpFlags::EMPTY,
            1,
            0,
            vec![Instruction::BackwardBackReference {
                captures: Box::new([]),
                ignore_case: false,
            }],
        );
        assert_eq!(
            execute(&ScratchCache::new(), &empty_backward_reference, &[], 0),
            Err(ExecError::InvalidProgram(
                ProgramError::EmptyBackReference { pc: 0 }
            ))
        );

        let invalid_back_reference = program(
            RegExpFlags::EMPTY,
            1,
            0,
            vec![Instruction::BackReference {
                captures: Box::new([1]),
                ignore_case: false,
            }],
        );
        assert_eq!(
            execute(&ScratchCache::new(), &invalid_back_reference, &[], 0),
            Err(ExecError::InvalidProgram(ProgramError::CaptureIndex {
                pc: 0,
                capture: 1,
            }))
        );
        let invalid_backward_reference = program(
            RegExpFlags::EMPTY,
            1,
            0,
            vec![Instruction::BackwardBackReference {
                captures: Box::new([1]),
                ignore_case: false,
            }],
        );
        assert_eq!(
            execute(&ScratchCache::new(), &invalid_backward_reference, &[], 0),
            Err(ExecError::InvalidProgram(ProgramError::CaptureIndex {
                pc: 0,
                capture: 1,
            }))
        );

        for (instructions, pc) in [
            (
                vec![
                    Instruction::LookAheadEnd { negative: false },
                    Instruction::Match,
                ],
                0,
            ),
            (
                vec![
                    Instruction::LookAhead {
                        negative: false,
                        target: 2,
                    },
                    Instruction::LookAheadEnd { negative: true },
                    Instruction::Match,
                ],
                1,
            ),
            (
                vec![
                    Instruction::LookAhead {
                        negative: false,
                        target: 1,
                    },
                    Instruction::Match,
                ],
                0,
            ),
            (
                vec![
                    Instruction::LookAhead {
                        negative: false,
                        target: 3,
                    },
                    Instruction::Jump { target: 3 },
                    Instruction::LookAheadEnd { negative: false },
                    Instruction::Match,
                ],
                1,
            ),
            (
                vec![
                    Instruction::LookAhead {
                        negative: false,
                        target: 3,
                    },
                    Instruction::Match,
                    Instruction::LookAheadEnd { negative: false },
                    Instruction::Match,
                ],
                1,
            ),
            (
                vec![
                    Instruction::LookAhead {
                        negative: false,
                        target: 3,
                    },
                    Instruction::Jump { target: 5 },
                    Instruction::LookAheadEnd { negative: false },
                    Instruction::LookAhead {
                        negative: false,
                        target: 6,
                    },
                    Instruction::Char {
                        value: u32::from(b'a'),
                        ignore_case: false,
                    },
                    Instruction::LookAheadEnd { negative: false },
                    Instruction::Match,
                ],
                1,
            ),
        ] {
            let invalid = program(RegExpFlags::EMPTY, 1, 0, instructions);
            assert_eq!(
                execute(&ScratchCache::new(), &invalid, &[], 0),
                Err(ExecError::InvalidProgram(
                    ProgramError::AssertionStructure { pc }
                ))
            );
        }
    }

    #[test]
    fn compiler_programs_execute_quantifiers_backtracking_and_captures() {
        let input = units("xxabbbc");
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &compile("ab+c", ""), &input, 0).unwrap()),
            Some(2..7)
        );

        let input = units("abc");
        let result = execute(&ScratchCache::new(), &compile("(a|ab)c", "y"), &input, 0)
            .unwrap()
            .unwrap();
        assert_eq!(result.capture(0).cloned(), Some(0..3));
        assert_eq!(result.capture(1).cloned(), Some(0..2));

        let input = units("aaab");
        assert_eq!(
            complete_range(
                execute(&ScratchCache::new(), &compile("(?:a?)*b", "y"), &input, 0).unwrap()
            ),
            Some(0..4)
        );
        assert_eq!(
            complete_range(
                execute(&ScratchCache::new(), &compile("a{2,4}?", "y"), &input, 0).unwrap()
            ),
            Some(0..2)
        );
    }

    #[test]
    fn compiler_programs_execute_unicode_and_ignore_case() {
        let input = units("x😀😀");
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &compile("😀+", "u"), &input, 0).unwrap()),
            Some(1..5)
        );

        assert_eq!(
            complete_range(
                execute(&ScratchCache::new(), &compile("a", "i"), &units("A"), 0).unwrap()
            ),
            Some(0..1)
        );
        assert_eq!(
            complete_range(
                execute(
                    &ScratchCache::new(),
                    &compile("[A-Z]", "iu"),
                    &units("k"),
                    0
                )
                .unwrap()
            ),
            Some(0..1)
        );
        assert_eq!(
            complete_range(
                execute(&ScratchCache::new(), &compile("[k]", "iu"), &[0x212a], 0).unwrap()
            ),
            Some(0..1)
        );
    }

    #[test]
    fn compiler_programs_execute_unicode_sets_string_algebra() {
        for (pattern, flags, input, expected) in [
            (r"^[[a-c]&&[b-d]]+$", "v", "bc", Some(0..2)),
            (r"^[[a-c]--b]+$", "v", "ac", Some(0..2)),
            (r"^[\q{ab|a}]b$", "v", "ab", Some(0..2)),
            (r"^[\q{ab|}]x$", "v", "x", Some(0..1)),
            (r"^[\q{|a}]*$", "v", "aaa", Some(0..3)),
            (r"^[\q{|a|ab}&&\q{|b|ab}]$", "v", "ab", Some(0..2)),
            (r"^[\q{|a|ab}--\q{b|ab}]$", "v", "a", Some(0..1)),
            (r"^[\q{A}&&\q{a}]$", "iv", "a", Some(0..1)),
            (r"^[\q{A}--\q{a}]$", "iv", "a", None),
            (r"^\p{RGI_Emoji_Flag_Sequence}$", "v", "🇨🇳", Some(0..4)),
        ] {
            assert_eq!(
                complete_range(
                    execute(
                        &ScratchCache::new(),
                        &compile(pattern, flags),
                        &units(input),
                        0
                    )
                    .unwrap()
                ),
                expected,
                "{pattern:?}/{flags} on {input:?}",
            );
        }
    }

    #[test]
    fn unicode_sets_string_lookbehind_preserves_pinned_quickjs_prev_placement() {
        for (pattern, input, expected) in [
            (r"(?<=[\q{ab}])c", "abc", None),
            (r"(?<=[\q{ab}])b", "ab", Some(1..2)),
            (r"(?<=[\q{ba}])a", "baa", Some(1..2)),
        ] {
            assert_eq!(
                complete_range(
                    execute(
                        &ScratchCache::new(),
                        &compile(pattern, "v"),
                        &units(input),
                        0
                    )
                    .unwrap()
                ),
                expected,
                "{pattern:?} on {input:?}",
            );
        }
    }

    #[test]
    fn compiler_programs_execute_backreferences_with_quickjs_empty_semantics() {
        for (pattern, input, complete, captures) in [
            (r"(ab)\1", "abab", 0..4, vec![Some(0..4), Some(0..2)]),
            (r"\1(a)", "a", 0..1, vec![Some(0..1), Some(0..1)]),
            (r"(a\1)", "a", 0..1, vec![Some(0..1), Some(0..1)]),
            (
                r"(a|(b))\2c",
                "ac",
                0..2,
                vec![Some(0..2), Some(0..1), None],
            ),
            (r"(a)?\1b", "b", 0..1, vec![Some(0..1), None]),
            (r"()\1x", "x", 0..1, vec![Some(0..1), Some(0..0)]),
        ] {
            let result = execute(
                &ScratchCache::new(),
                &compile(pattern, "u"),
                &units(input),
                0,
            )
            .unwrap()
            .unwrap();
            assert_eq!(result.capture(0), Some(&complete), "{pattern}");
            assert_eq!(result.captures(), captures.as_slice(), "{pattern}");
        }

        let empty_loop = execute(&ScratchCache::new(), &compile(r"^(a)?\1*$", ""), &[], 0)
            .unwrap()
            .unwrap();
        assert_eq!(empty_loop.capture(0), Some(&(0..0)));
        assert_eq!(empty_loop.capture(1), None);
    }

    #[test]
    fn forward_lookahead_is_zero_width_and_preserves_only_positive_captures() {
        for (pattern, input, expected) in [
            (r"^(?=a)a$", "a", true),
            (r"^(?!b)a$", "a", true),
            (r"^(?=b)a$", "a", false),
            (r"^(?!a)a$", "a", false),
            (r"^(?=(?=a)a)a$", "a", true),
            (r"^(?!(?!a))a$", "a", true),
        ] {
            assert_eq!(
                execute(
                    &ScratchCache::new(),
                    &compile(pattern, "u"),
                    &units(input),
                    0
                )
                .unwrap()
                .is_some(),
                expected,
                "{pattern}"
            );
        }

        let positive = execute(
            &ScratchCache::new(),
            &compile(r"^(?=(a+))\1$", "u"),
            &units("aaa"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(positive.captures(), &[Some(0..3), Some(0..3)]);

        let negative = execute(
            &ScratchCache::new(),
            &compile(r"^(?!b(a))a\1$", "u"),
            &units("a"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(negative.captures(), &[Some(0..1), None]);
    }

    #[test]
    fn lookbehind_runs_quickjs_reverse_programs_without_consuming_twice() {
        for (pattern, input, complete, captures) in [
            (r"(?<=ab)c", "abc", 2..3, vec![Some(2..3)]),
            (r"(?<=(\w){3})d", "abcd", 3..4, vec![Some(3..4), Some(0..1)]),
            (r"(?<=([ab]+))c", "abc", 2..3, vec![Some(2..3), Some(0..2)]),
            (
                r"(?<=(bc)|(cd)).",
                "abcdef",
                3..4,
                vec![Some(3..4), Some(1..3), None],
            ),
            (r"(?<=\1(a))b", "aab", 2..3, vec![Some(2..3), Some(1..2)]),
        ] {
            let result = execute(
                &ScratchCache::new(),
                &compile(pattern, "u"),
                &units(input),
                0,
            )
            .unwrap()
            .unwrap();
            assert_eq!(result.capture(0), Some(&complete), "{pattern}");
            assert_eq!(result.captures(), captures.as_slice(), "{pattern}");
        }

        let negative = execute(
            &ScratchCache::new(),
            &compile(r"(?<!(^|[ab]))\w{2}", "u"),
            &units("abcdef"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(negative.captures(), &[Some(3..5), None]);
    }

    #[test]
    fn nested_and_unicode_lookbehind_preserve_assertion_boundaries() {
        for (pattern, flags, input, complete) in [
            (r"(?<=(?=b)b)c", "u", "abc", 2..3),
            (r"(?<=(?<=a)b)c", "u", "abc", 2..3),
            (r"(?<=😀)x", "u", "😀x", 2..3),
            (r"(?<=😀)x", "", "😀x", 2..3),
            (r"(?<=^a)b", "u", "ab", 1..2),
            (r"(?<=\ba)b", "u", "ab", 1..2),
        ] {
            assert_eq!(
                complete_range(
                    execute(
                        &ScratchCache::new(),
                        &compile(pattern, flags),
                        &units(input),
                        0
                    )
                    .unwrap()
                ),
                Some(complete),
                "{pattern}/{flags}",
            );
        }

        let result = execute(
            &ScratchCache::new(),
            &compile(r"(?<=\1(\w))d", "iu"),
            &units("abcCd"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.captures(), &[Some(4..5), Some(3..4)]);
    }

    #[test]
    fn lookbehind_is_atomic_and_rolls_back_abandoned_captures() {
        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"(?<=(a|ba))c", "u"),
                &units("bac"),
                0
            )
            .unwrap()
            .is_some()
        );

        let result = execute(
            &ScratchCache::new(),
            &compile(r"(?:(?<=(a))b|a)", "u"),
            &units("a"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.captures(), &[Some(0..1), None]);

        let result = execute(
            &ScratchCache::new(),
            &compile(r"(?<!(a))b", "u"),
            &units("b"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.captures(), &[Some(0..1), None]);
    }

    #[test]
    fn reverse_character_reads_respect_unicode_capture_bounds() {
        let input = [0xd83d, 0xde00, 0xde00];
        assert_eq!(
            match_backward_back_reference(&input, 1, 2, 3, true, false),
            Some(2)
        );

        let at_start = captured(compile("", "uy").flags(), vec![Instruction::Prev]);
        assert_eq!(
            execute(&ScratchCache::new(), &at_start, &input, 0).unwrap(),
            None
        );
    }

    #[test]
    fn positive_lookahead_is_atomic_and_outer_backtracking_undoes_its_captures() {
        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"^(?=(a|ab))\1c$", "u"),
                &units("abc"),
                0
            )
            .unwrap()
            .is_none()
        );

        let result = execute(
            &ScratchCache::new(),
            &compile(r"^(?:(?=(a))b|a)$", "u"),
            &units("a"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.captures(), &[Some(0..1), None]);
    }

    #[test]
    fn annex_b_quantified_lookahead_terminates_and_resets_captures() {
        for pattern in [
            r"^(?=a)*a$",
            r"^(?=a)+a$",
            r"^(?=a)??a$",
            r"^(?=a){2}a$",
            r"^(?!b)*a$",
        ] {
            assert!(
                execute(&ScratchCache::new(), &compile(pattern, ""), &units("a"), 0)
                    .unwrap()
                    .is_some(),
                "{pattern}"
            );
        }

        for pattern in [r"^(?=(a))*a$", r"^(?=(a)){0}a$"] {
            let result = execute(&ScratchCache::new(), &compile(pattern, ""), &units("a"), 0)
                .unwrap()
                .unwrap();
            assert_eq!(result.captures(), &[Some(0..1), None], "{pattern}");
        }
    }

    #[test]
    fn backreferences_restore_backtracking_captures_and_apply_scoped_case_folding() {
        let result = execute(
            &ScratchCache::new(),
            &compile(r"^(a+)\1$", ""),
            &units("aaaaaa"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.capture(0), Some(&(0..6)));
        assert_eq!(result.capture(1), Some(&(0..3)));

        let result = execute(
            &ScratchCache::new(),
            &compile(r"^(a|ab)+\1$", ""),
            &units("abab"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.capture(0), Some(&(0..4)));
        assert_eq!(result.capture(1), Some(&(0..2)));

        let result = execute(
            &ScratchCache::new(),
            &compile(r"(a(b)?)+\2", ""),
            &units("aba"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.capture(0), Some(&(0..3)));
        assert_eq!(result.capture(1), Some(&(2..3)));
        assert_eq!(result.capture(2), None);

        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"(a)(?i:\1)", ""),
                &units("aA"),
                0
            )
            .unwrap()
            .is_some()
        );
        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"(a)(?-i:\1)", "i"),
                &units("aA"),
                0
            )
            .unwrap()
            .is_none()
        );
        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"(k)\1", "iu"),
                &units("kK"),
                0
            )
            .unwrap()
            .is_some()
        );
        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"(k)\1", "i"),
                &units("kK"),
                0
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn multi_capture_backreferences_use_the_first_participating_capture_only() {
        let first_unmatched = program(
            RegExpFlags::STICKY,
            3,
            0,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::SaveStart { capture: 2 },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 2 },
                Instruction::BackReference {
                    captures: Box::new([1, 2]),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        assert_eq!(
            complete_range(
                execute(&ScratchCache::new(), &first_unmatched, &units("aa"), 0).unwrap()
            ),
            Some(0..2)
        );

        let first_empty = program(
            RegExpFlags::STICKY,
            3,
            0,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::SaveStart { capture: 1 },
                Instruction::SaveEnd { capture: 1 },
                Instruction::SaveStart { capture: 2 },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 2 },
                Instruction::BackReference {
                    captures: Box::new([1, 2]),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &first_empty, &units("aa"), 0).unwrap()),
            Some(0..1)
        );

        let first_mismatch = program(
            RegExpFlags::STICKY,
            3,
            0,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::SaveStart { capture: 1 },
                Instruction::Char {
                    value: u32::from(b'a'),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 1 },
                Instruction::SaveStart { capture: 2 },
                Instruction::Char {
                    value: u32::from(b'b'),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 2 },
                Instruction::BackReference {
                    captures: Box::new([1, 2]),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        assert_eq!(
            execute(&ScratchCache::new(), &first_mismatch, &units("abb"), 0).unwrap(),
            None
        );

        let all_unmatched = program(
            RegExpFlags::STICKY,
            3,
            0,
            vec![
                Instruction::SaveStart { capture: 0 },
                Instruction::BackReference {
                    captures: Box::new([1, 2]),
                    ignore_case: false,
                },
                Instruction::SaveEnd { capture: 0 },
                Instruction::Match,
            ],
        );
        assert_eq!(
            complete_range(execute(&ScratchCache::new(), &all_unmatched, &[], 0).unwrap()),
            Some(0..0)
        );
    }

    #[test]
    fn unicode_backreferences_respect_capture_end_and_code_point_boundaries() {
        let deseret = [
            0xd801, 0xdc00, // U+10400
            0xd801, 0xdc28, // U+10428
        ];
        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"(\u{10400})\1", "iu"),
                &deseret,
                0
            )
            .unwrap()
            .is_some()
        );

        let split_pair = [
            u16::from(b'f'),
            u16::from(b'o'),
            u16::from(b'o'),
            0xd834,
            u16::from(b'b'),
            u16::from(b'a'),
            u16::from(b'r'),
            0xd834,
            0xdc00,
        ];
        assert!(
            execute(
                &ScratchCache::new(),
                &compile(r"foo(.+)bar\1", "u"),
                &split_pair,
                0
            )
            .unwrap()
            .is_none()
        );

        let lone_surrogates = [
            u16::from(b'f'),
            u16::from(b'o'),
            u16::from(b'o'),
            0xd834,
            u16::from(b'b'),
            u16::from(b'a'),
            u16::from(b'r'),
            0xd834,
            0xd834,
        ];
        assert_eq!(
            complete_range(
                execute(
                    &ScratchCache::new(),
                    &compile(r"foo(.+)bar\1", "u"),
                    &lone_surrogates,
                    0
                )
                .unwrap()
            ),
            Some(0..8)
        );
    }

    #[test]
    fn nullable_finite_quantifiers_roll_back_zero_advance_captures() {
        let result = execute(&ScratchCache::new(), &compile("(a?)?", ""), &[], 0)
            .unwrap()
            .unwrap();
        assert_eq!(result.capture(0), Some(&(0..0)));
        assert_eq!(result.capture(1), None);

        let result = execute(
            &ScratchCache::new(),
            &compile("(a|){0,2}", ""),
            &units("a"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.capture(0), Some(&(0..1)));
        assert_eq!(result.capture(1), Some(&(0..1)));
    }

    #[test]
    fn class_shorthand_complements_fold_before_outer_inversion() {
        for input in [[0x017f], [0x212a]] {
            assert_eq!(
                execute(&ScratchCache::new(), &compile(r"[\W]", "iu"), &input, 0).unwrap(),
                None
            );
            assert_eq!(
                complete_range(
                    execute(&ScratchCache::new(), &compile(r"[^\W]", "iu"), &input, 0).unwrap()
                ),
                Some(0..1)
            );
            assert_eq!(
                complete_range(
                    execute(&ScratchCache::new(), &compile(r"[\W]", "i"), &input, 0).unwrap()
                ),
                Some(0..1)
            );
            assert_eq!(
                execute(&ScratchCache::new(), &compile(r"[^\W]", "i"), &input, 0).unwrap(),
                None
            );
        }
    }

    #[test]
    fn nested_quantifier_backtracking_restores_every_capture_group() {
        let cache = ScratchCache::new();
        for (pattern, input, expected) in [
            (
                r"^((a)(b)?|(a)(b)(c))+c$",
                "ababcc",
                vec![
                    Some(0..6),
                    Some(2..5),
                    None,
                    None,
                    Some(2..3),
                    Some(3..4),
                    Some(4..5),
                ],
            ),
            (
                r"^((a)(b)?|(a)(b)(c))+c$",
                "ababc",
                vec![
                    Some(0..5),
                    Some(2..4),
                    Some(2..3),
                    Some(3..4),
                    None,
                    None,
                    None,
                ],
            ),
            (
                r"^((a+)(b+)?)+ab$",
                "aabaaab",
                vec![Some(0..7), Some(3..5), Some(3..5), None],
            ),
            (
                r"^(?:(a)|(b)|(c)|(d)){2,5}?(a)(b)$",
                "abcdab",
                vec![
                    Some(0..6),
                    None,
                    None,
                    None,
                    Some(3..4),
                    Some(4..5),
                    Some(5..6),
                ],
            ),
            (
                r"^((a){1,3}(b){0,2}){2}ab$",
                "aaabbab",
                vec![Some(0..7), Some(2..5), Some(2..3), Some(4..5)],
            ),
            (
                r"^((a)|(b)){3,4}(c)$",
                "ababc",
                vec![Some(0..5), Some(3..4), None, Some(3..4), Some(4..5)],
            ),
            (
                r"^((a)|(b)){3,4}(c)$",
                "abac",
                vec![Some(0..4), Some(2..3), Some(2..3), None, Some(3..4)],
            ),
        ] {
            let compiled = compile(pattern, "");
            let result = execute(&cache, &compiled, &units(input), 0)
                .unwrap()
                .unwrap();
            assert_eq!(
                result.captures(),
                expected.as_slice(),
                "{pattern} on {input}"
            );
        }

        // Many capture groups inside a quantified alternation with backtracking
        // and scratch reuse across changing group counts.
        let mut many_pattern = alloc::string::String::from("^(?:");
        for i in 0..48 {
            if i > 0 {
                many_pattern.push('|');
            }
            many_pattern.push_str("(a)");
        }
        many_pattern.push_str("|(ab))+b$");
        let many = compile(&many_pattern, "");
        let result = execute(&cache, &many, &units("ababb"), 0).unwrap().unwrap();
        let mut expected = vec![None; 50];
        expected[0] = Some(0..5);
        expected[49] = Some(2..4);
        assert_eq!(result.captures(), expected.as_slice());

        // Reuse the larger cached scratch for a smaller pattern and back again.
        let small = compile(r"^(a|ab)+b$", "");
        let result = execute(&cache, &small, &units("ababb"), 0)
            .unwrap()
            .unwrap();
        assert_eq!(result.captures(), &[Some(0..5), Some(2..4)]);
        let result = execute(&cache, &many, &units("aab"), 0).unwrap().unwrap();
        let mut expected_small = vec![None; 50];
        expected_small[0] = Some(0..3);
        expected_small[1] = Some(1..2);
        assert_eq!(result.captures(), expected_small.as_slice());
    }

    #[test]
    fn lookaround_merge_and_rollback_preserve_every_capture_group() {
        let cache = ScratchCache::new();
        for (pattern, flags, input, expected) in [
            // Positive lookahead succeeds with inner split, merges into outer
            // split, then outer branch fails and must roll back merged captures.
            (
                r"^(?:(?=(a|ab)(c|cd))x|ab(c)d)$",
                "u",
                "abcd",
                vec![Some(0..4), None, None, Some(2..3)],
            ),
            // Nested positive lookaheads inside a failing outer branch roll back
            // every inner capture cleanly.
            (
                r"^(?:(?=(a)(?=(b|bc)(d))bc)x|ab(c)d)$",
                "u",
                "abcd",
                vec![Some(0..4), None, None, None, Some(2..3)],
            ),
            // Nested positive lookaheads that succeed retain every capture from
            // both outer and inner assertions.
            (
                r"^(?=(a)(?=(b|bc)(d))bcd)abcd$",
                "u",
                "abcd",
                vec![Some(0..4), Some(0..1), Some(1..3), Some(3..4)],
            ),
            // Top-level positive lookahead (no outer control frame) followed by
            // backtracking that modifies and rolls back subsequent captures.
            (
                r"^(?=(a|ab))\1(?:(c)x|(c)d)$",
                "u",
                "acd",
                vec![Some(0..3), Some(0..1), None, Some(1..2)],
            ),
            // Quantified positive lookahead rewriting captures across iterations
            // and rolling back when the final suffix forces an alternate branch.
            (
                r"^(?:(?=(ab|a))\1|a)+b$",
                "u",
                "aabb",
                vec![Some(0..4), Some(1..3)],
            ),
            (
                r"^(?:(?=(ab|a))\1|a)+b$",
                "u",
                "aab",
                vec![Some(0..3), None],
            ),
            // Negative lookahead inside outer split discards its inner captures
            // whether it rejects or succeeds.
            (
                r"^(?:(?!(a)(b)c)(a)b|(a)(b)c)$",
                "u",
                "abc",
                vec![Some(0..3), None, None, None, Some(0..1), Some(1..2)],
            ),
            // Positive lookbehind merged into outer split, then rolled back on
            // outer failure.
            (
                r"^ab(?:(?<=(a)(b))x|(c))$",
                "u",
                "abc",
                vec![Some(0..3), None, None, Some(2..3)],
            ),
        ] {
            let compiled = compile(pattern, flags);
            let result = execute(&cache, &compiled, &units(input), 0)
                .unwrap()
                .unwrap();
            assert_eq!(
                result.captures(),
                expected.as_slice(),
                "{pattern} on {input}"
            );
        }
    }

    #[test]
    fn repeat_checkpoint_reuse_and_branch_rollback_restore_every_capture() {
        let cache = ScratchCache::new();
        for (pattern, input, expected) in [
            // Greedy ClassRepeat pops and re-pushes at the same control depth
            // repeatedly; captures after it must roll back on every retry.
            (
                r"^([ab]+)(b)(a)?b$",
                "ababab",
                vec![Some(0..6), Some(0..3), Some(3..4), Some(4..5)],
            ),
            (
                r"^([ab]+)(b)(a)?b$",
                "abaabb",
                vec![Some(0..6), Some(0..4), Some(4..5), None],
            ),
            (
                r"^([ab]+)(?:(b)(c)x|(b)(a))b$",
                "ababab",
                vec![Some(0..6), Some(0..3), None, None, Some(3..4), Some(4..5)],
            ),
            // Lazy ClassRepeat pops and re-pushes at the same control depth
            // while expanding forward.
            (
                r"^([ab]+?)(?:(b)(c)x|(b)(a))b$",
                "aaabab",
                vec![Some(0..6), Some(0..3), None, None, Some(3..4), Some(4..5)],
            ),
            (
                r"^(?:([ab]+)(b)x|([ab]+)(a))$",
                "ababa",
                vec![Some(0..5), None, None, Some(0..4), Some(4..5)],
            ),
        ] {
            let compiled = compile(pattern, "");
            let unoptimized = crate::compiler::compile_unoptimized(&units(pattern), &[]);
            let result = execute(&cache, &compiled, &units(input), 0)
                .unwrap()
                .unwrap();
            let reference = execute(&ScratchCache::new(), &unoptimized, &units(input), 0)
                .unwrap()
                .unwrap();
            assert_eq!(
                result.captures(),
                expected.as_slice(),
                "{pattern} on {input}"
            );
            assert_eq!(result, reference, "{pattern} on {input}");
        }
    }

    #[test]
    fn undo_stamps_deduplicate_merge_and_compact_on_checkpoint_wraparound() {
        // 1. Multi-level positive lookahead merge into an outer frame that
        // already recorded some of the same slots, above a grandparent frame.
        let mut state = AttemptState::new(3, 2, 0).unwrap();
        // Grandparent G: records capture slot 0 (None -> Some(10))
        state.push_backtrack(10).unwrap();
        let grandparent_id = state.controls.last().unwrap().checkpoint;
        state.set_capture(0, Some(10)).unwrap();
        assert_eq!(state.undo.len(), 1);

        // Parent A: records slot 2 (None -> Some(20)) and register 0 (Unset -> Counter(1))
        state.push_backtrack(20).unwrap();
        let parent_id = state.controls.last().unwrap().checkpoint;
        state.set_capture(2, Some(20)).unwrap();
        state.set_capture(2, Some(21)).unwrap(); // same checkpoint: must not push
        state.set_register(0, RegisterValue::Counter(1)).unwrap();
        state.set_register(0, RegisterValue::Counter(2)).unwrap(); // same checkpoint: must not push
        assert_eq!(state.undo.len(), 3);

        // LookAhead L above A (target = 51 -> end pc = 50):
        // Modifies slot 0 (in G, not A), slot 2 (already in A), slot 4 (fresh),
        // register 0 (already in A), register 1 (fresh).
        state.push_lookahead(false, 51).unwrap();
        state.set_capture(0, Some(30)).unwrap();
        state.set_capture(2, Some(32)).unwrap();
        state.set_capture(4, Some(34)).unwrap();
        state.set_register(0, RegisterValue::Counter(3)).unwrap();
        state.set_register(1, RegisterValue::Position(99)).unwrap();

        // Nested Split S inside L modifies the same slots again.
        state.push_backtrack(40).unwrap();
        state.set_capture(0, Some(40)).unwrap();
        state.set_capture(2, Some(42)).unwrap();
        state.set_capture(4, Some(44)).unwrap();
        state.set_register(0, RegisterValue::Counter(4)).unwrap();
        state.set_register(1, RegisterValue::Position(100)).unwrap();

        // Merge L (and inner S) into A.
        state.finish_positive_lookahead(50).unwrap();
        assert_eq!(state.controls.len(), 2);
        // A already had slot 2 & reg 0; merge adds only slot 0, slot 4, reg 1 (total 1 + 2 + 3 = 6).
        assert_eq!(state.undo.len(), 6);
        assert_eq!(state.stamps[0], parent_id);
        assert_eq!(state.stamps[2], parent_id);
        assert_eq!(state.stamps[4], parent_id);
        assert_eq!(state.stamps[state.captures.len()], parent_id);
        assert_eq!(state.stamps[state.captures.len() + 1], parent_id);

        // Subsequent writes under A must deduplicate in O(1) without growing undo.
        state.set_capture(0, Some(50)).unwrap();
        state.set_capture(2, Some(52)).unwrap();
        state.set_capture(4, Some(54)).unwrap();
        state.set_register(0, RegisterValue::Counter(5)).unwrap();
        state.set_register(1, RegisterValue::Position(101)).unwrap();
        assert_eq!(state.undo.len(), 6);

        // Roll back A: slot 0 reverts to G's Some(10) and stamp reverts to grandparent_id;
        // slot 2, slot 4, reg 0, reg 1 revert to None / Unset.
        let parent_frame = state.controls.pop().unwrap();
        state.rollback_to(parent_frame.undo_len);
        state.sync_current_checkpoint();
        assert_eq!(state.captures[0], Some(10));
        assert_eq!(state.captures[2], None);
        assert_eq!(state.captures[4], None);
        assert_eq!(state.registers[0], RegisterValue::Unset);
        assert_eq!(state.registers[1], RegisterValue::Unset);
        assert_eq!(state.stamps[0], grandparent_id);
        // Writing slot 0 again under G must still deduplicate.
        state.set_capture(0, Some(60)).unwrap();
        assert_eq!(state.undo.len(), 1);
        // Roll back G: slot 0 reverts to None.
        let grandparent_frame = state.controls.pop().unwrap();
        state.rollback_to(grandparent_frame.undo_len);
        state.sync_current_checkpoint();
        assert_eq!(state.captures[0], None);
        assert!(state.undo.is_empty());

        // 2. Checkpoint counter wraparound compacts active frames and stamps.
        state.next_checkpoint = u32::MAX - 1;
        state.push_backtrack(1).unwrap();
        assert_eq!(state.controls[0].checkpoint, u32::MAX - 1);
        state.set_capture(0, Some(1)).unwrap();
        state.set_register(0, RegisterValue::Counter(7)).unwrap();
        // Next push hits u32::MAX and triggers compact_checkpoints().
        state.push_backtrack(2).unwrap();
        assert_eq!(state.controls[0].checkpoint, 1);
        assert_eq!(state.controls[1].checkpoint, 2);
        assert_eq!(state.next_checkpoint, 3);
        state.set_capture(0, Some(2)).unwrap();
        state.set_capture(0, Some(3)).unwrap(); // deduplicates under compacted id 2
        assert_eq!(state.undo.len(), 3);
        let f2 = state.controls.pop().unwrap();
        state.rollback_to(f2.undo_len);
        state.sync_current_checkpoint();
        assert_eq!(state.captures[0], Some(1));
        assert_eq!(state.stamps[0], 1);
        state.set_capture(0, Some(4)).unwrap(); // deduplicates under compacted id 1
        assert_eq!(state.undo.len(), 2);
        let f1 = state.controls.pop().unwrap();
        state.rollback_to(f1.undo_len);
        state.sync_current_checkpoint();
        assert_eq!(state.captures[0], None);
        assert_eq!(state.registers[0], RegisterValue::Unset);

        // Wraparound with empty control stack resets cleanly.
        state.next_checkpoint = u32::MAX;
        state.push_backtrack(3).unwrap();
        assert_eq!(state.controls[0].checkpoint, 1);
        assert_eq!(state.next_checkpoint, 2);
    }

    #[test]
    fn non_backtracking_matches_do_not_allocate_undo_stamps() {
        let cache = ScratchCache::new();
        let mut pattern = alloc::string::String::new();
        for i in 0..32 {
            pattern.push_str(&format!("(?<g{i}>a)"));
        }
        let compiled = compile(&pattern, "d");
        let input = units(&"a".repeat(32));
        let result = execute(&cache, &compiled, &input, 0).unwrap().unwrap();
        assert_eq!(result.captures().len(), 33);
        assert_eq!(result.capture(0), Some(&(0..32)));
        assert_eq!(result.capture(32), Some(&(31..32)));

        let spare = cache.spare.borrow();
        let state = spare.as_ref().unwrap();
        assert_eq!(state.stamps.capacity(), 0);
        assert_eq!(state.undo.capacity(), 0);
        assert_eq!(state.controls.capacity(), 0);
        assert!(size_of::<Undo>() <= size_of::<Option<usize>>() + 8);
    }

    #[test]
    fn fast_program_and_plans_match_unoptimized_across_general_patterns() {
        let cache = ScratchCache::new();
        let cases: &[(&str, &str, &[&str])] = &[
            // Literal & case-insensitive literals (including Kelvin/long-s in /iu)
            ("hello", "", &["", "hel", "hello", "xxhelloyy", "HELLO"]),
            (
                "sk",
                "i",
                &["sk", "SK", "Sk", "xxsKyy", "\u{017F}k", "s\u{212A}"],
            ),
            (
                "sk",
                "iu",
                &["sk", "SK", "\u{017F}k", "s\u{212A}", "\u{017F}\u{212A}"],
            ),
            // StartOrEndClass (^\s+|\s+$ and multiline)
            (
                r"^\s+|\s+$",
                "",
                &["", "   ", "  abc  ", "abc", "\t\nabc\r\n", "  a\nb  "],
            ),
            (r"^\s+|\s+$", "m", &["", "a\n  b  \nc", "  x", "x  "]),
            // SingleClassRepeat & auto-possessified single-char repeats
            (r"[a-z]+", "", &["", "123", "123abc456", "a", "Zabc"]),
            (r"\d+", "", &["", "abc", "a123b45", "9"]),
            (
                r"[a-z]+:[0-9]+",
                "",
                &["abc:123", "abc:", "a1:2", "foo:42bar"],
            ),
            (r"[a-z]+$", "", &["abc", "123abc", "abc1", "a\nb"]),
            (r"[a-z]+a", "", &["aaaa", "baaa", "bbb", "za"]),
            // Greedy optional groups with and without captures (OP_JUMP_IF_NOT_BYTE/BITMAP)
            (
                r"(https?://)?([a-z0-9.-]+)(:[0-9]+)?(/[^\s]*)?",
                "i",
                &[
                    "http://example.com:8080/a/b",
                    "example.com/path",
                    "HTTPS://sub.host.io",
                    "://bad",
                    "",
                ],
            ),
            (
                r"(a)?(b)?(c)?d",
                "",
                &["d", "ad", "bd", "cd", "abd", "abcd", "xyz"],
            ),
            (r"(a+)?\1b", "", &["b", "aab", "aaab", "ab"]),
            // 3+ branch alternations (OP_BYTE_DISPATCH left-to-right priority)
            (
                r"alpha|apple|beta|gamma|delta|epsilon",
                "",
                &["xxalphayy", "xxappleyy", "delta", "epsilons", "zzz", "alph"],
            ),
            (
                r"ab|a|ac|b|c",
                "",
                &["ab", "ac", "a", "b", "c", "d", "xab", "xac"],
            ),
            (
                r"foo|bar|baz|qux|quux",
                "i",
                &["FOO", "BaZ", "QUUX", "nope", "xxBARyy"],
            ),
            // Required literal & end-anchored max length
            (
                r"[a-z]{1,4}NEEDLE[0-9]{1,3}",
                "",
                &[
                    "zzzzzzzzzzzzzzzzzzzzabNEEDLE99",
                    "NEEDLE1",
                    "aaaaaaaaaNEEDLE",
                    "aNEEDLE123",
                ],
            ),
            (
                r"[a-z]{2,4}END$",
                "",
                &["abEND", "abcdefghijEND", "aEND", "abENDx"],
            ),
            // Lookarounds, backreferences, empty matches, Unicode astral
            (
                r"(?<=\b[a-z]{2})\d+(?!\d)",
                "",
                &["ab123", "abc123", "ab12a", "123"],
            ),
            (r"([a-z])=\1", "i", &["a=a", "a=A", "a=b", "Z=z"]),
            (r"\p{Emoji}+", "u", &["hello", "hi 😀🚀!", "🚀"]),
            // FollowStop lazy & greedy skipping (single-line, dotAll, multiline $)
            (
                r"<[^>]*?>",
                "",
                &[
                    "plain",
                    "<a><b>",
                    "before <tag attr='1'> after",
                    "<unclosed",
                ],
            ),
            (
                r"<!--[\s\S]*?-->",
                "",
                &[
                    "no comment",
                    "a <!-- one --> b <!-- two -->",
                    "<!-- unclosed --",
                    "<!---->",
                ],
            ),
            (
                r".*?foo",
                "",
                &["foofoo", "abc\ndef_foo", "zzzzzzzzzzzzzzzzfoo", "nope"],
            ),
            (r".*?$", "m", &["", "abc", "abc\ndef", "\n", "a\r\nb"]),
            (
                r".*foo",
                "",
                &["foo", "xxxfooyyyfoo", "abc\ndef_foo", "nope"],
            ),
            // 2-branch disjoint & overlapping alternations
            (
                r"foo|bar",
                "",
                &["", "foo", "bar", "xxfooyy", "xxbaryy", "baz"],
            ),
            (r"ab|ac", "", &["ab", "ac", "ad", "xxabyy", "xxacyy"]),
            (r"(foo)|(bar)", "i", &["FOO", "BaR", "xxfooyy", "none"]),
            // Disjoint optional & unbounded repetitions
            (
                r"(?:[0-9]+)?[a-z]+",
                "",
                &["abc", "123abc", "123", "123!abc"],
            ),
            (
                r"(?:[a-z]+)*[0-9]+",
                "",
                &["123", "abc123", "abc", "123abc456"],
            ),
            // SPAN_ONLY FastPlan with captures (exec vs find equivalence)
            (r"(abc)", "", &["abc", "xxabcyy", "ab", ""]),
            (r"(abc)|(def)", "", &["abc", "def", "xxdefyy", "ab"]),
            (
                r"(?:([a-z]+)|([0-9]+))",
                "",
                &["hello", "12345", "___hi___", "___99___"],
            ),
            // Latin-1 case-insensitive canonicalization across 0x80..0xFF
            (r"[à-ö]+", "i", &["ÀÁÂ", "àáâ", "Ö", "×", "abcÀödef"]),
            // LeftmostFirst DFA edge cases (ordered priority, anchors, lazy, empty, URI)
            (r"a|ab", "", &["a", "ab", "ba", "bab", "c"]),
            (r"ab|a", "", &["a", "ab", "ac", "ba", "bab", "c"]),
            (
                r"(?:ab|a)(?:b|c)",
                "",
                &["ab", "ac", "abb", "abc", "xabcy", "a"],
            ),
            (r"(?:a|b)*?a", "", &["a", "ba", "bbba", "bbb", "aab"]),
            (r"a*$", "", &["", "a", "aaa", "bbb", "bba", "bab"]),
            (r"(a|ab)$", "", &["a", "ab", "xab", "xa", "abc"]),
            (
                r"qqqq|qqq|qq|q|ZZZZ|ZZZ|ZZ|Z|llll|ll|l|uu|u|UU|U",
                "g",
                &["abc", "qqqqq", "xxZZZyy", "xllluu", "U"],
            ),
            (
                r"(((\w+):\/\/)([^\/:]*)(:(\d+))?)?([^#?]*)(\?([^#]*))?(#(.*))?",
                "",
                &[
                    "",
                    "http://example.com:8080/path/to/page?a=1&b=2#frag",
                    "/relative/path?query=1",
                    "https://host/only#hash",
                    "plain-text-no-scheme",
                ],
            ),
        ];

        for &(pattern, flags, inputs) in cases {
            let opt = compile(pattern, flags);
            let unopt = crate::compiler::compile_unoptimized(&units(pattern), &units(flags));
            for &text in inputs {
                let u16_input = units(text);
                let is_latin1 = u16_input.iter().all(|&u| u <= 0xFF);
                let latin1_input: Vec<u8> = if is_latin1 {
                    u16_input.iter().map(|&u| u as u8).collect()
                } else {
                    Vec::new()
                };
                for start in 0..=u16_input.len() {
                    let expected = execute(&cache, &unopt, &u16_input, start).unwrap();
                    let got_u16 = execute(&cache, &opt, &u16_input, start).unwrap();
                    assert_eq!(
                        got_u16, expected,
                        "UTF-16 exec mismatch for /{pattern}/{flags} on {text:?}@{start}"
                    );
                    let mut lease = cache.lease();
                    let got_span_u16 = lease.find_utf16(&opt, &u16_input, start, || false).unwrap();
                    let expected_span = expected.as_ref().and_then(|m| m.capture(0).cloned());
                    assert_eq!(
                        got_span_u16, expected_span,
                        "UTF-16 find mismatch for /{pattern}/{flags} on {text:?}@{start}"
                    );
                    if is_latin1 {
                        let got_span_l1 = lease
                            .find_latin1(&opt, &latin1_input, start, || false)
                            .unwrap();
                        assert_eq!(
                            got_span_l1, expected_span,
                            "Latin-1 find mismatch for /{pattern}/{flags} on {text:?}@{start}"
                        );
                        let got_fast_l1 = lease
                            .find_latin1_fast(&opt, &latin1_input, start, || false)
                            .unwrap();
                        assert_eq!(
                            got_fast_l1, expected_span,
                            "Latin-1 find_fast mismatch for /{pattern}/{flags} on {text:?}@{start}"
                        );
                        let matched_l1 = lease
                            .exec_latin1(&opt, &latin1_input, start, || false)
                            .unwrap();
                        let got_l1 = if matched_l1 {
                            Some(lease.to_match().unwrap())
                        } else {
                            None
                        };
                        assert_eq!(
                            got_l1, expected,
                            "Latin-1 exec mismatch for /{pattern}/{flags} on {text:?}@{start}"
                        );
                    }
                }
            }
        }
    }
}
