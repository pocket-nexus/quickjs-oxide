//! The publication validator: run once per code unit, so the main loop can
//! index registers, constants, children and targets without further checks.
//! A failure is an internal error of the lowering, never a JavaScript
//! exception.

use alloc::{vec, vec::Vec};
use core::fmt;

use super::{Capture, CodeUnit, Format, Insn, NO_SPILL, Opcode, flags};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidateErrorKind {
    EmptyCode,
    /// The last instruction falls through past the end of the code.
    FallsOffEnd,
    /// `register_count` is below `1 + parameters + locals`.
    LayoutOverflow,
    Register(u32),
    WideRegister(u32),
    /// A call's callee, receiver or arguments reach past `register_count`.
    CallWindow,
    /// The element range of `NewArray` reaches past `register_count`.
    RegisterRange,
    Target(u32),
    Constant(u32),
    Child(u32),
    /// A child id that is not yet published.
    UnpublishedChild(u32),
    Capture(u32),
    /// A child captures a register this unit does not have.
    ChildCapture(u32),
    /// `start < end <= code.len()` does not hold.
    HandlerRange,
    /// Two handler ranges overlap without nesting, or an enclosing handler
    /// precedes one nested in it.
    HandlerNesting,
    /// The position table is out of `pc` order or names a `pc` past the
    /// code.
    LineTable,
    /// An arrow function marked as a constructor.
    Flags,
    /// A cache site at or past the unit's `ic_count`.
    Site(u32),
    /// A spill access that does not name the unit's spill register and one
    /// of its slots.
    Spill,
    /// A Perceus `MaybeUnique` (`rc < 255`) register reached an untracked
    /// alias, heap store, call, or return without `EscapeReg` or linear move.
    UnescapedUnique(u32),
    /// A `ReuseObjectLit` instruction has an invalid count, overlapping
    /// candidate register, or out-of-range field/constant window.
    ReuseRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidateError {
    /// The instruction or handler index the error is at, when there is one.
    pub at: Option<u32>,
    pub kind: ValidateErrorKind,
}

impl fmt::Display for ValidateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid code unit: {:?}", self.kind)?;
        if let Some(at) = self.at {
            write!(f, " at {at}")?;
        }
        Ok(())
    }
}

impl core::error::Error for ValidateError {}

fn fail<T>(at: Option<u32>, kind: ValidateErrorKind) -> Result<T, ValidateError> {
    Err(ValidateError { at, kind })
}

/// Checks every operand of `unit`. `published` finds the units already in
/// the store; children must be among them.
pub fn validate<'a>(
    unit: &CodeUnit,
    published: &dyn Fn(super::CodeUnitId) -> Option<&'a CodeUnit>,
) -> Result<(), ValidateError> {
    use ValidateErrorKind as E;
    let len = unit.code.len() as u32;
    let registers = unit.register_count as u32;
    let Some(last) = unit.code.last() else {
        return fail(None, E::EmptyCode);
    };
    if !last.op.is_terminator() {
        return fail(Some(len - 1), E::FallsOffEnd);
    }
    if unit.temp_base() > registers {
        return fail(None, E::LayoutOverflow);
    }
    if unit.has(flags::ARROW) && unit.has(flags::CONSTRUCTOR) {
        return fail(None, E::Flags);
    }
    if unit.has(flags::PERCEUS_UNIQUE) && unit.has(flags::ASYNC | flags::GENERATOR | flags::DERIVED)
    {
        return fail(None, E::Flags);
    }
    let positions = &unit.debug.positions;
    if positions.windows(2).any(|pair| pair[0].pc >= pair[1].pc)
        || positions
            .last()
            .is_some_and(|last| last.pc as usize >= unit.code.len())
    {
        return fail(None, E::LineTable);
    }
    for (index, &child) in unit.children.iter().enumerate() {
        let Some(child_unit) = published(child) else {
            return fail(Some(index as u32), E::UnpublishedChild(child.0));
        };
        for capture in &child_unit.captures {
            match *capture {
                Capture::None => {}
                Capture::Register(r) if (r as u32) < registers => {}
                Capture::Outer(i) if (i as usize) < unit.captures.len() => {}
                Capture::Slot(i) if unit.spill_register != NO_SPILL && i < unit.spill_slots => {}
                Capture::Register(r) | Capture::Outer(r) | Capture::Slot(r) => {
                    return fail(Some(index as u32), E::ChildCapture(r as u32));
                }
            }
        }
    }

    for (pc, insn) in unit.code.iter().enumerate() {
        let at = Some(pc as u32);
        let register = |r: u8| {
            if (r as u32) < registers {
                Ok(())
            } else {
                fail(at, E::Register(r as u32))
            }
        };
        let target = |t: u32| {
            if t < len {
                Ok(())
            } else {
                fail(at, E::Target(t))
            }
        };
        match insn.op.format() {
            Format::None | Format::Key => {}
            Format::A | Format::AInt | Format::AKey | Format::ACount => {
                register(insn.a)?;
            }
            Format::ACapture => {
                register(insn.a)?;
                if insn.imm as usize >= unit.captures.len() {
                    return fail(at, E::Capture(insn.imm));
                }
            }
            Format::AB | Format::ABInt | Format::ABKey => {
                register(insn.a)?;
                register(insn.b)?;
            }
            Format::ABC => {
                register(insn.a)?;
                register(insn.b)?;
                register(insn.c)?;
            }
            Format::AConst => {
                register(insn.a)?;
                // A regular expression reads its source and its flags.
                let count = match insn.op {
                    Opcode::NewRegExp => 2,
                    _ => 1,
                };
                if u64::from(insn.imm) + count > u64::from(unit.constant_count) {
                    return fail(at, E::Constant(insn.imm));
                }
            }
            Format::ABRange => {
                register(insn.a)?;
                if insn.imm > 0 && insn.b as u64 + insn.imm as u64 > registers as u64 {
                    return fail(at, E::RegisterRange);
                }
            }
            Format::AConstRange => {
                register(insn.a)?;
                let count = u16::from_le_bytes([insn.b, insn.c]);
                if u64::from(insn.imm) + u64::from(count) > u64::from(unit.constant_count) {
                    return fail(at, E::Constant(insn.imm));
                }
            }
            Format::AChild => {
                register(insn.a)?;
                if insn.imm as usize >= unit.children.len() {
                    return fail(at, E::Child(insn.imm));
                }
            }
            Format::Call => {
                register(insn.a)?;
                // Call, CallPerceus and TailCall: callee, arguments. The others:
                // receiver or callee, then callee or new.target, then arguments.
                let operands = match insn.op {
                    Opcode::Call | Opcode::TailCall | Opcode::CallPerceus => 1,
                    Opcode::CallSpread | Opcode::NewSpread => 3,
                    _ => 2,
                };
                if insn.b as u32 + operands + insn.c as u32 > registers {
                    return fail(at, E::CallWindow);
                }
            }
            Format::Jump => target(insn.imm)?,
            Format::AJump | Format::AShortJump => {
                register(insn.a)?;
                target(insn.imm)?;
            }
            Format::ABJump => {
                register(insn.a)?;
                register(insn.b)?;
                target(insn.imm)?;
            }
            Format::AWide => {
                register(insn.a)?;
                if insn.imm >= registers {
                    return fail(at, E::WideRegister(insn.imm));
                }
            }
        }
        if insn.op == Opcode::FinishObjectLit
            && !unit
                .code
                .get(insn.imm as usize)
                .is_some_and(|creator| creator.op == Opcode::NewObjectLit && creator.a == insn.a)
        {
            return fail(at, E::Target(insn.imm));
        }
        // A spill access names the unit's spill register and one of its slots.
        if matches!(
            insn.op,
            Opcode::LoadSlot | Opcode::StoreSlot | Opcode::NewSpill
        ) {
            let spill = if insn.op == Opcode::NewSpill {
                insn.a
            } else {
                insn.b
            };
            let slot = if insn.op == Opcode::NewSpill {
                u32::from(unit.spill_slots).saturating_sub(1)
            } else {
                insn.imm
            };
            if unit.spill_register == NO_SPILL
                || u16::from(spill) != unit.spill_register
                || (insn.op != Opcode::NewSpill && slot >= u32::from(unit.spill_slots))
                || (insn.op == Opcode::NewSpill && insn.imm != u32::from(unit.spill_slots))
            {
                return fail(at, E::Spill);
            }
        }
        if insn.op == Opcode::ReuseObjectLit {
            let count = insn.imm >> 24;
            let pool_start = insn.imm & 0x00ff_ffff;
            let dst = u32::from(insn.a);
            let candidate = u32::from(insn.b);
            if count == 0
                || count > 16
                || dst + count > registers
                || (candidate >= dst && candidate < dst + count)
                || u64::from(pool_start) + u64::from(count) > u64::from(unit.constant_count)
            {
                return fail(at, E::ReuseRange);
            }
        }
        if let Some(site) = insn.site()
            && site >= unit.ic_count
        {
            return fail(at, E::Site(site));
        }
    }

    for (index, handler) in unit.handlers.iter().enumerate() {
        let at = Some(index as u32);
        if handler.start >= handler.end || handler.end > len {
            return fail(at, E::HandlerRange);
        }
        if handler.target >= len {
            return fail(at, E::Target(handler.target));
        }
        if handler.register as u32 >= registers {
            return fail(at, E::Register(handler.register as u32));
        }
        // Lookup takes the first covering entry, so an entry may only be
        // followed by entries that are disjoint from it or enclose it.
        for later in &unit.handlers[index + 1..] {
            let disjoint = later.end <= handler.start || handler.end <= later.start;
            let encloses = later.start <= handler.start && handler.end <= later.end;
            if !disjoint && !encloses {
                return fail(at, E::HandlerNesting);
            }
        }
    }

    verify_ownership(unit)
}

/// Abstract register state in the Perceus ownership & primitive-type lattice:
/// `Primitive (0) < Safe (1) < MaybeUnique (2)`.
///
/// - `Primitive`: guaranteed non-heap primitive (`Int32`, `Number`, `Bool`,
///   `Undefined`, `Null`, `Empty`). Never needs `EscapeReg` or `DropReg`.
/// - `Safe`: primitive, or a heap reference whose saturating counter is
///   `RC_SATURATED (255)`. Safe to copy, store in the heap, or pass anywhere.
/// - `MaybeUnique`: may hold a uniquely-owned (`rc == 1`) Perceus allocation.
///   Must be linearly moved (`MoveUnique`), reused (`ReuseObjectLit`), dropped
///   (`DropReg`), passed via `CallPerceus`, or escaped (`EscapeReg`) before
///   reaching any aliasing or heap-storing instruction.
const STATE_PRIMITIVE: u8 = 0;
const STATE_SAFE: u8 = 1;
const STATE_MAYBE_UNIQUE: u8 = 2;

fn verify_ownership(unit: &CodeUnit) -> Result<(), ValidateError> {
    let introduces_unique = unit.has(flags::PERCEUS_UNIQUE)
        || unit.code.iter().any(|insn| {
            (insn.op == Opcode::NewObjectLit && insn.b != 0)
                || matches!(insn.op, Opcode::ReuseObjectLit | Opcode::CallPerceus)
        });
    if !introduces_unique {
        // Monotonicity: entry states are `<= STATE_SAFE` and no instruction in
        // `unit` can elevate a state above `STATE_SAFE`, so `STATE_MAYBE_UNIQUE`
        // is unreachable at every PC.
        return Ok(());
    }

    let len = unit.code.len();
    let regs = unit.register_count as usize;
    let mut visited = vec![false; len];
    let mut states = vec![STATE_PRIMITIVE; len * regs];
    let mut current = vec![STATE_PRIMITIVE; regs];

    // Entry state at PC 0: `this` and formal parameters are `MaybeUnique` when
    // the unit opts into `PERCEUS_UNIQUE`, else `Safe`; locals/temps start
    // `UNDEFINED` (`Primitive`).
    visited[0] = true;
    let entry_param_state = if unit.has(flags::PERCEUS_UNIQUE) {
        STATE_MAYBE_UNIQUE
    } else {
        STATE_SAFE
    };
    let bound = (1 + unit.parameter_count as usize).min(regs);
    states[..bound].fill(entry_param_state);

    // Pre-collect Gosub return PCs so `Ret` propagates abstract states soundly.
    let gosub_returns: Vec<usize> = unit
        .code
        .iter()
        .enumerate()
        .filter_map(|(pc, insn)| (insn.op == Opcode::Gosub && pc + 1 < len).then_some(pc + 1))
        .collect();

    let mut changed = true;
    while changed {
        changed = false;
        for pc in 0..len {
            if !visited[pc] {
                continue;
            }
            let base = pc * regs;
            current.copy_from_slice(&states[base..base + regs]);

            // Propagate pre-instruction state along any covering exception handlers
            // (an instruction might throw before completing its destination write).
            let pc32 = pc as u32;
            for handler in &unit.handlers {
                if handler.start <= pc32 && pc32 < handler.end {
                    let t = handler.target as usize;
                    let tbase = t * regs;
                    let mut h_changed = !visited[t];
                    visited[t] = true;
                    for r in 0..regs {
                        let incoming = if r == handler.register as usize {
                            STATE_SAFE
                        } else {
                            current[r]
                        };
                        if incoming > states[tbase + r] {
                            states[tbase + r] = incoming;
                            h_changed = true;
                        }
                    }
                    if h_changed && t <= pc {
                        changed = true;
                    }
                }
            }

            step_ownership(unit, pc, &unit.code[pc], &mut current)?;

            let mut merge = |target: usize, state: &[u8]| {
                if target >= len {
                    return;
                }
                let tbase = target * regs;
                let mut t_changed = !visited[target];
                visited[target] = true;
                for r in 0..regs {
                    if state[r] > states[tbase + r] {
                        states[tbase + r] = state[r];
                        t_changed = true;
                    }
                }
                if t_changed && target <= pc {
                    changed = true;
                }
            };

            let insn = unit.code[pc];
            match insn.op {
                Opcode::Jmp | Opcode::JmpBack => merge(insn.imm as usize, &current),
                Opcode::Gosub => {
                    merge(insn.imm as usize, &current);
                }
                Opcode::Ret => {
                    for &ret_pc in &gosub_returns {
                        merge(ret_pc, &current);
                    }
                }
                Opcode::Return
                | Opcode::ReturnUndefined
                | Opcode::TailCall
                | Opcode::TailCallMethod
                | Opcode::Throw
                | Opcode::ThrowConstAssign
                | Opcode::ThrowReference
                | Opcode::ThrowInternal => {}
                _ => {
                    if insn.has_target() {
                        merge(insn.imm as usize, &current);
                    }
                    if pc + 1 < len {
                        merge(pc + 1, &current);
                    }
                }
            }
        }
    }

    // Final verification pass over all reachable instructions once the fixpoint settles.
    for (pc, &is_visited) in visited.iter().enumerate() {
        if !is_visited {
            continue;
        }
        let base = pc * regs;
        current.copy_from_slice(&states[base..base + regs]);
        step_ownership(unit, pc, &unit.code[pc], &mut current)?;
    }

    Ok(())
}

fn step_ownership(
    unit: &CodeUnit,
    pc: usize,
    insn: &Insn,
    state: &mut [u8],
) -> Result<(), ValidateError> {
    use Opcode as O;
    use ValidateErrorKind as E;
    let at = Some(pc as u32);
    let check_safe = |state: &[u8], r: usize| -> Result<(), ValidateError> {
        if state[r] == STATE_MAYBE_UNIQUE {
            fail(at, E::UnescapedUnique(r as u32))
        } else {
            Ok(())
        }
    };
    let set = |state: &mut [u8], r: u8, s: u8| {
        if (r as usize) < state.len() {
            state[r as usize] = s;
        }
    };

    match insn.op {
        // ---- Perceus ownership primitives ----
        O::MoveUnique => {
            let src = state[insn.b as usize];
            if insn.a != insn.b {
                state[insn.b as usize] = STATE_PRIMITIVE;
            }
            state[insn.a as usize] = src;
        }
        O::DropReg => {
            state[insn.a as usize] = STATE_PRIMITIVE;
        }
        O::EscapeReg => {
            if state[insn.a as usize] == STATE_MAYBE_UNIQUE {
                state[insn.a as usize] = STATE_SAFE;
            }
        }
        O::ReuseObjectLit => {
            let count = (insn.imm >> 24) as usize;
            let dst = insn.a as usize;
            for r in dst..dst + count {
                check_safe(state, r)?;
            }
            state[insn.b as usize] = STATE_PRIMITIVE;
            state[dst] = STATE_MAYBE_UNIQUE;
        }
        O::CallPerceus => {
            let callee = insn.b as usize;
            check_safe(state, callee)?;
            let argc = insn.c as usize;
            for r in (callee + 2)..(callee + 1 + argc) {
                check_safe(state, r)?;
            }
            state[(callee + 1)..(callee + 1 + argc)].fill(STATE_PRIMITIVE);
            state[insn.a as usize] = STATE_MAYBE_UNIQUE;
        }

        // ---- Object literal construction ----
        O::NewObjectLit => {
            let tracked = insn.b != 0;
            set(
                state,
                insn.a,
                if tracked {
                    STATE_MAYBE_UNIQUE
                } else {
                    STATE_SAFE
                },
            );
        }
        O::InitField => {
            // `a` is the literal under construction (`MaybeUnique` or `Safe`);
            // `b` is the stored field value, which must already be `Safe`.
            check_safe(state, insn.b as usize)?;
        }
        O::FinishObjectLit => {
            // Records only `ShapeId` in `IcStore`, preserving `a`'s ownership state.
        }

        // ---- Moves and constants ----
        O::Mov => {
            check_safe(state, insn.b as usize)?;
            state[insn.a as usize] = state[insn.b as usize];
        }
        O::Swap => {
            check_safe(state, insn.a as usize)?;
            check_safe(state, insn.b as usize)?;
            state.swap(insn.a as usize, insn.b as usize);
        }
        O::LoadWide => {
            check_safe(state, insn.imm as usize)?;
            state[insn.a as usize] = state[insn.imm as usize];
        }
        O::StoreWide => {
            check_safe(state, insn.a as usize)?;
            state[insn.imm as usize] = state[insn.a as usize];
        }
        O::LoadInt | O::LoadUndefined | O::LoadNull | O::LoadTrue | O::LoadFalse | O::LoadEmpty => {
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::LoadConst | O::LoadFunction | O::NewRegExp | O::NewArrayK | O::MakeClosure => {
            set(state, insn.a, STATE_SAFE);
        }
        O::CheckInit | O::CheckCellInit | O::CheckCtor => {
            // Non-escaping TDZ / constructor tag checks.
        }

        // ---- Pure receiver / type / strict-equality inspections (borrow-safe) ----
        O::GetField => {
            // Receiver `b` may be `MaybeUnique` (slow-path getters/Proxies saturate `rc`).
            // Loaded property value is from the heap, hence `Safe`.
            set(state, insn.a, STATE_SAFE);
        }
        O::GetElem => {
            // Receiver `b` may be `MaybeUnique`; key `c` must be `Safe` (ToPropertyKey).
            check_safe(state, insn.c as usize)?;
            set(state, insn.a, STATE_SAFE);
        }
        O::TypeOf => {
            set(state, insn.a, STATE_SAFE);
        }
        O::Not
        | O::IsUndefinedOrNull
        | O::IsUndefined
        | O::IsNull
        | O::TypeOfIsUndefined
        | O::TypeOfIsFunction => {
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::StrictEq | O::StrictNeq => {
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::JTrue
        | O::JFalse
        | O::JUndefinedOrNull
        | O::JStrictEq
        | O::JStrictNeq
        | O::JEqI
        | O::JNeqI
        | O::JStrictEqI
        | O::JStrictNeqI => {
            // Pure boolean / strict-eq branch tests never escape operands.
        }

        // ---- Returns ----
        O::Return => {
            if !unit.has(flags::PERCEUS_UNIQUE) {
                check_safe(state, insn.a as usize)?;
            }
        }
        O::ReturnUndefined | O::Nop | O::Jmp | O::JmpBack | O::InitialYield | O::AsyncStart => {}
        O::Gosub => set(state, insn.a, STATE_PRIMITIVE),
        O::Ret => check_safe(state, insn.a as usize)?,

        // ---- Generic fallback for all other opcodes ----
        _ => {
            // Require all register inputs read by `insn` to be `Safe`, then mark
            // written destination registers according to primitive vs general result.
            match insn.op.format() {
                Format::None | Format::Key | Format::Jump => {}
                Format::A
                | Format::AInt
                | Format::AKey
                | Format::ACount
                | Format::ACapture
                | Format::AConst
                | Format::AConstRange
                | Format::AChild
                | Format::AWide => {
                    // Instructions in Format::A* that read `a` before writing or without writing:
                    if matches!(
                        insn.op,
                        O::SetGlobal
                            | O::DefineGlobal
                            | O::StoreCaptured
                            | O::CloseCell
                            | O::ClearCell
                            | O::IterClose
                            | O::IterCheckObject
                            | O::CallStaticBlock
                            | O::PutSuperValue
                            | O::NamePrivateMethod
                            | O::Yield
                            | O::YieldStar
                            | O::Await
                            | O::Throw
                    ) {
                        let count = if insn.op == O::PutSuperValue { 4 } else { 1 };
                        for offset in 0..count {
                            if (insn.a as usize + offset) < state.len() {
                                check_safe(state, insn.a as usize + offset)?;
                            }
                        }
                    }
                }
                Format::AJump | Format::AShortJump => {
                    check_safe(state, insn.a as usize)?;
                }
                Format::AB | Format::ABInt | Format::ABKey => {
                    // Opcodes that also read `a` (as target object/cell/value):
                    if matches!(
                        insn.op,
                        O::SetField
                            | O::DefineField
                            | O::DefineGetter
                            | O::DefineSetter
                            | O::StoreCell
                            | O::StoreSlot
                            | O::SetProto
                            | O::DefineMethod
                            | O::SetFunctionName
                            | O::IterCloseThrow
                            | O::MakeClass
                            | O::InitFields
                            | O::RunStaticInit
                            | O::InitThis
                            | O::InitThisCell
                            | O::CheckDerivedReturn
                            | O::SetHomeObject
                            | O::CopyData
                            | O::PutRef
                    ) {
                        check_safe(state, insn.a as usize)?;
                    }
                    if insn.op == O::GetSuperValue {
                        for offset in 0..3 {
                            if (insn.b as usize + offset) < state.len() {
                                check_safe(state, insn.b as usize + offset)?;
                            }
                        }
                    } else {
                        check_safe(state, insn.b as usize)?;
                    }
                }
                Format::ABJump => {
                    check_safe(state, insn.a as usize)?;
                    check_safe(state, insn.b as usize)?;
                }
                Format::ABC => {
                    if matches!(
                        insn.op,
                        O::SetElem
                            | O::DefineElem
                            | O::AppendSpread
                            | O::DefineMethodComputed
                            | O::IterResult
                            | O::InstallFields
                            | O::PutPrivate
                            | O::DefinePrivate
                            | O::CallPrivateSetter
                            | O::CopyDataExcluded
                    ) {
                        check_safe(state, insn.a as usize)?;
                    }
                    check_safe(state, insn.b as usize)?;
                    check_safe(state, insn.c as usize)?;
                }
                Format::ABRange => {
                    for offset in 0..(insn.imm as usize) {
                        check_safe(state, insn.b as usize + offset)?;
                    }
                }
                Format::Call => {
                    let operands = match insn.op {
                        O::Call | O::TailCall => 1,
                        O::CallSpread | O::NewSpread => 3,
                        _ => 2,
                    };
                    for offset in 0..(operands + insn.c as usize) {
                        check_safe(state, insn.b as usize + offset)?;
                    }
                }
            }

            // Update written destination register(s).
            let writes_primitive = matches!(
                insn.op,
                O::BitNot
                    | O::BitAnd
                    | O::BitOr
                    | O::BitXor
                    | O::Shl
                    | O::Sar
                    | O::Shr
                    | O::BitAndI
                    | O::BitOrI
                    | O::BitXorI
                    | O::ShlI
                    | O::SarI
                    | O::ShrI
                    | O::Eq
                    | O::Neq
                    | O::Lt
                    | O::Lte
                    | O::Gt
                    | O::Gte
                    | O::InstanceOf
                    | O::In
                    | O::DeleteField
                    | O::DeleteElem
                    | O::DeleteGlobal
                    | O::PrivateIn
                    | O::PrivateBrandIn
            );
            let out_state = if writes_primitive {
                STATE_PRIMITIVE
            } else {
                STATE_SAFE
            };
            match insn.op {
                O::SetField
                | O::DefineField
                | O::DefineGetter
                | O::DefineSetter
                | O::SetElem
                | O::DefineElem
                | O::SetGlobal
                | O::DefineGlobal
                | O::DeclareGlobal
                | O::DeclareGlobalLet
                | O::DeclareGlobalConst
                | O::CheckGlobalVar
                | O::CheckGlobalLexical
                | O::StoreCell
                | O::StoreCaptured
                | O::StoreSlot
                | O::ClearCell
                | O::ThrowInternal
                | O::SetProto
                | O::DefineMethod
                | O::DefineMethodComputed
                | O::SetFunctionName
                | O::ThrowType
                | O::ThrowReference
                | O::ThrowConstAssign
                | O::IterClose
                | O::IterCloseThrow
                | O::IterCheckObject
                | O::InstallFields
                | O::InitFields
                | O::RunStaticInit
                | O::CallStaticBlock
                | O::PutSuperValue
                | O::InitThisCell
                | O::InitThisCaptured
                | O::SetHomeObject
                | O::NamePrivateMethod
                | O::PutPrivate
                | O::DefinePrivate
                | O::CallPrivateSetter
                | O::CopyData
                | O::CopyDataExcluded
                | O::PutRef
                | O::Throw
                | O::TailCall
                | O::TailCallMethod => {}
                O::AppendSpread => set(state, insn.b, STATE_PRIMITIVE),
                O::IterStart | O::IterStartAsync => {
                    set(state, insn.a, STATE_SAFE);
                    set(state, insn.a.saturating_add(1), STATE_SAFE);
                    set(state, insn.a.saturating_add(2), STATE_PRIMITIVE);
                }
                O::IterNext | O::IterResult => {
                    set(state, insn.a, STATE_SAFE);
                    set(state, insn.c, STATE_PRIMITIVE);
                }
                O::IterCall | O::Yield | O::YieldStar => {
                    set(state, insn.a, STATE_SAFE);
                    set(state, insn.a.saturating_add(1), STATE_PRIMITIVE);
                }
                O::MakeClass => {
                    set(state, insn.a, STATE_SAFE);
                    set(state, insn.b, STATE_SAFE);
                }
                _ => {
                    if !insn.has_target() || insn.op == O::ForInNext {
                        set(state, insn.a, out_state);
                    }
                }
            }
        }
    }
    Ok(())
}
