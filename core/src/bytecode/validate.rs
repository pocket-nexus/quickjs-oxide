//! The publication validator: run once per code unit, so the main loop can
//! index registers, constants, children and targets without further checks.
//! A failure is an internal error of the lowering, never a JavaScript
//! exception.

use alloc::{vec, vec::Vec};
use core::fmt;

use super::{
    Capture, CodeUnit, Format, Insn, NO_SPILL, Opcode, REUSE_POOL_MASK, REUSE_TREE_FLAG, flags,
    perceus_call, perceus_flags,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidateErrorKind {
    EmptyCode,
    /// The last instruction falls through past the end of the code.
    FallsOffEnd,
    /// `register_count` is below `1 + parameters + locals`.
    LayoutOverflow,
    Register(u32),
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
    if unit.spill_register != NO_SPILL
        && (u32::from(unit.spill_register) >= registers || unit.spill_slots == 0)
    {
        return fail(None, E::Spill);
    }
    if unit.has(flags::ARROW) && unit.has(flags::CONSTRUCTOR) {
        return fail(None, E::Flags);
    }
    if unit.has(flags::PERCEUS_UNIQUE) && unit.has(flags::ASYNC | flags::GENERATOR | flags::DERIVED)
    {
        return fail(None, E::Flags);
    }
    if unit.has(flags::PERCEUS_CTOR)
        && (unit.has(flags::ASYNC | flags::GENERATOR | flags::DERIVED | flags::PERCEUS_UNIQUE)
            || !unit.has(flags::CONSTRUCTOR))
    {
        return fail(None, E::Flags);
    }
    if unit.borrow_args != 0 {
        if unit.has(flags::ASYNC | flags::GENERATOR | flags::DERIVED | flags::ARGUMENTS) {
            return fail(None, E::Flags);
        }
        if unit.has(flags::PERCEUS_UNIQUE) && (unit.borrow_args & 1) != 0 {
            return fail(None, E::Flags);
        }
        let valid_mask = if unit.parameter_count >= 8 {
            0xffu8
        } else {
            (1u8 << unit.parameter_count) - 1
        };
        if unit.borrow_args & !valid_mask != 0 {
            return fail(None, E::Flags);
        }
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
            Format::ABC | Format::ABCInt => {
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
                // Call and non-method CallPerceus: callee, arguments. The others:
                // receiver or callee, then callee or new.target, then arguments.
                let operands = match insn.op {
                    Opcode::Call => 1,
                    Opcode::CallPerceus if (insn.imm & perceus_call::METHOD) == 0 => 1,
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
        }
        // Multi-register operands beyond the single-register format checks.
        match insn.op {
            Opcode::IterStart
            | Opcode::IterStartAsync
            | Opcode::IterClose
            | Opcode::IterCloseThrow => {
                if u32::from(insn.a) + 3 > registers {
                    return fail(at, E::RegisterRange);
                }
            }
            Opcode::IterNext
            | Opcode::IterResult
            | Opcode::IterCallNext
            | Opcode::IterNextRaw
            | Opcode::GetSuperValue => {
                if u32::from(insn.b) + 3 > registers {
                    return fail(at, E::RegisterRange);
                }
            }
            Opcode::IterCall => {
                if u32::from(insn.a) + 2 > registers || u32::from(insn.b) + 3 > registers {
                    return fail(at, E::RegisterRange);
                }
            }
            Opcode::PutSuperValue => {
                if u32::from(insn.a) + 4 > registers {
                    return fail(at, E::RegisterRange);
                }
            }
            Opcode::Yield | Opcode::YieldStar => {
                if u32::from(insn.a) + 2 > registers {
                    return fail(at, E::RegisterRange);
                }
            }
            _ => {}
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
            let pool_start = insn.imm & REUSE_POOL_MASK;
            let dst = u32::from(insn.a);
            let candidate = u32::from(insn.b);
            if count == 0
                || count as usize > super::MAX_REUSE_FIELDS
                || dst + count > registers
                || (candidate >= dst && candidate < dst + count)
                || u64::from(pool_start) + u64::from(count) > u64::from(unit.constant_count)
            {
                return fail(at, E::ReuseRange);
            }
        }
        if insn.op == Opcode::ReuseSpreadLit {
            let count = insn.imm >> 24;
            let pool_start = insn.imm & REUSE_POOL_MASK;
            let dst = u32::from(insn.a);
            let candidate = u32::from(insn.b);
            let span = count.max(1);
            if count as usize > super::MAX_REUSE_FIELDS
                || dst + span > registers
                || (candidate >= dst && candidate < dst + span)
                || u64::from(pool_start) + u64::from(count) > u64::from(unit.constant_count)
            {
                return fail(at, E::ReuseRange);
            }
        }
        if insn.op == Opcode::NewPackedStruct {
            let Some(desc) = unit.packed_schemas.get(insn.imm as usize) else {
                return fail(at, E::ReuseRange);
            };
            let count = desc.keys.len() as u32;
            if count == 0
                || count as usize > super::MAX_PACKED_FIELDS
                || desc.keys.len() != desc.types.len()
                || insn.c > 2
                || u32::from(insn.b) + count > registers
            {
                return fail(at, E::ReuseRange);
            }
        }
        if insn.op == Opcode::ReusePackedStruct {
            let Some(desc) = unit.packed_schemas.get(insn.imm as usize) else {
                return fail(at, E::ReuseRange);
            };
            let count = desc.keys.len() as u32;
            let dst = u32::from(insn.a);
            let candidate = u32::from(insn.b);
            if count == 0
                || count as usize > super::MAX_PACKED_FIELDS
                || desc.keys.len() != desc.types.len()
                || insn.c > 3
                || (((insn.c & 2) != 0) != unit.has(flags::PERCEUS_UNIQUE))
                || dst + count > registers
                || (candidate >= dst && candidate < dst + count)
            {
                return fail(at, E::ReuseRange);
            }
        }
        if insn.op == Opcode::TakeUniqueSlot && insn.a == insn.b {
            return fail(at, E::UnescapedUnique(u32::from(insn.b)));
        }
        #[cfg(feature = "f32")]
        match insn.op {
            Opcode::F32Unary if insn.imm > super::f32_unary::MAX_OP => {
                return fail(at, E::Flags);
            }
            Opcode::F32Binary if insn.imm > super::f32_binary::MAX_OP => {
                return fail(at, E::Flags);
            }
            Opcode::F32Cmp if insn.imm == 0 || insn.imm > u32::from(super::f32_cmp::ALL) => {
                return fail(at, E::Flags);
            }
            Opcode::JCmpF32 if insn.c == 0 || insn.c > super::f32_cmp::ALL => {
                return fail(at, E::Flags);
            }
            _ => {}
        }
        if insn.op == Opcode::TakeUniqueElem && insn.a == insn.b {
            return fail(at, E::UnescapedUnique(u32::from(insn.b)));
        }
        if insn.op == Opcode::ReuseArrayWith && (insn.a == insn.b || insn.a == insn.c) {
            return fail(at, E::ReuseRange);
        }
        if insn.op == Opcode::ReuseArrayOp {
            if insn.imm > super::array_op::MAX_OP {
                return fail(at, E::Flags);
            }
            let uses_c = matches!(
                insn.imm,
                super::array_op::INSERT
                    | super::array_op::REMOVE_AT
                    | super::array_op::SWAP
                    | super::array_op::TRUNCATE
            );
            let c_conflicts_a = matches!(
                insn.imm,
                super::array_op::INSERT | super::array_op::REMOVE_AT | super::array_op::TRUNCATE
            );
            if insn.a == insn.b
                || (uses_c && insn.b == insn.c)
                || (c_conflicts_a && insn.a == insn.c)
            {
                return fail(at, E::ReuseRange);
            }
        }
        if insn.op == Opcode::NewArray && insn.c > 2 {
            return fail(at, E::ReuseRange);
        }
        if insn.op == Opcode::CallPerceus {
            if insn.imm
                & !(perceus_call::BORROW_MASK
                    | perceus_call::BORROW_ONLY
                    | perceus_call::TREE_RETURN
                    | perceus_call::METHOD
                    | perceus_call::UNIQUE_RETURN
                    | perceus_call::DROP_MASK)
                != 0
            {
                return fail(at, E::Flags);
            }
            let drop_mask =
                ((insn.imm & perceus_call::DROP_MASK) >> perceus_call::DROP_SHIFT) as u8;
            if ((insn.imm & (perceus_call::METHOD | perceus_call::UNIQUE_RETURN)) != 0
                || drop_mask != 0)
                && (insn.imm & perceus_call::BORROW_ONLY) == 0
            {
                return fail(at, E::Flags);
            }
            let borrow_mask = (insn.imm & perceus_call::BORROW_MASK) as u8;
            if (drop_mask & !borrow_mask) != 0 {
                return fail(at, E::Flags);
            }
            let valid_mask = if insn.c >= 8 {
                0xffu8
            } else {
                (1u8 << insn.c) - 1
            };
            if borrow_mask & !valid_mask != 0 {
                return fail(at, E::CallWindow);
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

/// Abstract register state in the Perceus ownership & borrowing lattice:
///
/// ```text
///                        Poison (7)
///              /             |             \
///      UniqueFrozen (3) UniqueParent (4) BorrowedLocal (6)
///              \             |             /     |
///               \            |      BorrowedParam (5)
///                \           |           /
///                     MaybeUnique (2)
///                            |
///                         Safe (1)
///                            |
///                      Primitive (0)
/// ```
///
/// - `Primitive`: guaranteed non-heap primitive (`Int32`, `Number`, `Bool`,
///   `Undefined`, `Null`, `Empty`). Never needs `EscapeReg` or `DropReg`.
/// - `Safe`: primitive, or a heap reference whose saturating counter is
///   `RC_SATURATED (255)`. Safe to copy, store in the heap, or pass anywhere.
/// - `MaybeUnique`: may hold a uniquely-owned (`rc == 1`) Perceus allocation
///   whose fields/elements are all `Safe`, with zero active local borrows.
/// - `UniqueFrozen`: a `MaybeUnique` register currently lent out to one or more
///   `BorrowedLocal` registers (via `BorrowReg` or `ToObject`). Cannot be
///   moved, dropped, reused, mutated, or escaped while frozen; automatically
///   unfreezes back to `MaybeUnique` once zero `BorrowedLocal` registers remain.
/// - `UniqueParent`: may hold a uniquely-owned (`rc == 1`) Perceus container
///   that owns `rc == 1` leaf child values in its slots/elements. Reading a
///   property/element yields `BorrowedLocal`, and `DropReg`/`EscapeReg` require
///   no live `BorrowedLocal` register.
/// - `BorrowedParam`: read-only borrowed formal parameter (`CodeUnit::borrow_args`)
///   owned by the caller. Cannot alias any local `MaybeUnique` / `UniqueParent`,
///   and cannot be moved, dropped, reused, returned, mutated, or escaped; may
///   be read or forwarded as a borrowed argument to `CallPerceus`.
/// - `BorrowedLocal`: temporary read-only alias of a local `UniqueFrozen` or
///   `UniqueParent` child. Cannot escape, move, drop, reuse, or return; reading
///   a field on it yields `Safe`.
/// - `Poison`: join of incompatible ownership/borrow states; unreadable.
const STATE_PRIMITIVE: u8 = 0;
const STATE_SAFE: u8 = 1;
const STATE_MAYBE_UNIQUE: u8 = 2;
const STATE_UNIQUE_FROZEN: u8 = 3;
/// Depth-1 uniquely-owned parent: its fields/elements hold only `<= MaybeUnique`
/// leaf values, so reading one level yields a leaf `STATE_BORROWED_LOCAL`.
const STATE_UNIQUE_PARENT: u8 = 4;
/// Arbitrary-depth uniquely-owned tree container (`TREE_PARAM0` or nested
/// parent children): reading any non-primitive field yields `STATE_BORROWED_TREE`.
const STATE_UNIQUE_TREE: u8 = 5;
const STATE_BORROWED_PARAM: u8 = 6;
/// Borrow of a leaf (`MaybeUnique`/`UniqueFrozen`, or depth-1 child of
/// `STATE_UNIQUE_PARENT`): its own fields are guaranteed `Safe`.
const STATE_BORROWED_LOCAL: u8 = 7;
/// Borrow of a possibly-nested unique container (`UniqueParent`/`UniqueTree`,
/// or a field loaded from `UniqueTree`/`BorrowedTree`/`TREE_BORROW` param):
/// reading any non-primitive field stays `STATE_BORROWED_TREE`.
const STATE_BORROWED_TREE: u8 = 8;
/// Register overwritten by a callee's overlapping register window: unreadable
/// until re-written, and guaranteed not to borrow any caller `UniqueParent`.
const STATE_CLOBBERED: u8 = 9;
const STATE_POISON: u8 = 10;

#[inline]
const fn is_parent_or_tree(s: u8) -> bool {
    s == STATE_UNIQUE_PARENT || s == STATE_UNIQUE_TREE
}

#[inline]
const fn is_local_borrow(s: u8) -> bool {
    s == STATE_BORROWED_LOCAL || s == STATE_BORROWED_TREE
}

#[inline]
const fn is_local_borrow_or_poison(s: u8) -> bool {
    is_local_borrow(s) || s == STATE_POISON
}

#[inline]
fn join_state(a: u8, b: u8, tree_borrow: bool) -> u8 {
    if a == b {
        return a;
    }
    if a <= STATE_SAFE && b <= STATE_SAFE {
        return a.max(b);
    }
    if a <= STATE_SAFE {
        return b;
    }
    if b <= STATE_SAFE {
        return a;
    }
    if a == STATE_POISON || b == STATE_POISON {
        return STATE_POISON;
    }
    if a == STATE_CLOBBERED || b == STATE_CLOBBERED {
        return STATE_POISON;
    }
    if a == STATE_MAYBE_UNIQUE {
        return b;
    }
    if b == STATE_MAYBE_UNIQUE {
        return a;
    }
    match (a, b) {
        (STATE_UNIQUE_PARENT, STATE_UNIQUE_TREE) | (STATE_UNIQUE_TREE, STATE_UNIQUE_PARENT) => {
            STATE_UNIQUE_TREE
        }
        (STATE_BORROWED_PARAM, STATE_BORROWED_LOCAL)
        | (STATE_BORROWED_LOCAL, STATE_BORROWED_PARAM) => {
            if tree_borrow {
                STATE_BORROWED_TREE
            } else {
                STATE_BORROWED_LOCAL
            }
        }
        (STATE_BORROWED_PARAM, STATE_BORROWED_TREE)
        | (STATE_BORROWED_TREE, STATE_BORROWED_PARAM)
        | (STATE_BORROWED_LOCAL, STATE_BORROWED_TREE)
        | (STATE_BORROWED_TREE, STATE_BORROWED_LOCAL) => STATE_BORROWED_TREE,
        _ => STATE_POISON,
    }
}

fn verify_ownership(unit: &CodeUnit) -> Result<(), ValidateError> {
    let introduces_unique = unit.has(flags::PERCEUS_UNIQUE | flags::PERCEUS_CTOR)
        || unit.borrow_args != 0
        || unit.perceus_flags != 0
        || unit.code.iter().any(|insn| {
            (insn.op == Opcode::NewObjectLit && insn.b != 0)
                || (matches!(insn.op, Opcode::NewArray | Opcode::ConcatN) && insn.c != 0)
                || (insn.op == Opcode::NewPackedStruct && insn.c != 0)
                || matches!(
                    insn.op,
                    Opcode::ReuseObjectLit
                        | Opcode::ReuseSpreadLit
                        | Opcode::ReusePackedStruct
                        | Opcode::TakeUniqueSlot
                        | Opcode::TakeUniqueElem
                        | Opcode::ReuseArrayWith
                        | Opcode::ReuseArrayOp
                        | Opcode::CallPerceus
                        | Opcode::NewPerceus
                        | Opcode::BorrowReg
                )
        });
    if !introduces_unique {
        // Monotonicity: entry states are `<= STATE_SAFE` and no instruction in
        // `unit` can elevate a state above `STATE_SAFE`, so non-safe states
        // are unreachable at every PC.
        return Ok(());
    }

    const MAX_OWNERSHIP_CELLS: usize = 16 * 1024 * 1024;
    const MAX_RET_CELLS: usize = 2 * 1024 * 1024;

    let len = unit.code.len();
    let regs = unit.register_count as usize;
    let Some(cells) = len.checked_mul(regs) else {
        return fail(None, ValidateErrorKind::LayoutOverflow);
    };
    if cells > MAX_OWNERSHIP_CELLS {
        return fail(None, ValidateErrorKind::LayoutOverflow);
    }
    let has_ret = unit.code.iter().any(|insn| insn.op == Opcode::Ret);
    if has_ret && cells > MAX_RET_CELLS {
        return fail(None, ValidateErrorKind::LayoutOverflow);
    }
    let mut visited = vec![false; len];
    let mut states = vec![STATE_PRIMITIVE; cells];
    let mut current = vec![STATE_PRIMITIVE; regs];

    // Entry state at PC 0: `this` and formal parameters start `Safe`, refined by:
    // - `PERCEUS_UNIQUE`: parameter 0 (`r1`) starts `MaybeUnique`.
    // - `PERCEUS_CTOR`: `this` (`r0`) starts `MaybeUnique`.
    // - `borrow_args`: each set bit `k` marks parameter `k` (`r_{1+k}`) `BorrowedParam`.
    // Locals/temps start `UNDEFINED` (`Primitive`).
    visited[0] = true;
    let bound = (1 + unit.parameter_count as usize).min(regs);
    states[..bound].fill(STATE_SAFE);
    if unit.has(flags::PERCEUS_UNIQUE) {
        if bound > 1 {
            states[1] = if unit.perceus_flags & perceus_flags::TREE_PARAM0 != 0 {
                STATE_UNIQUE_TREE
            } else {
                STATE_MAYBE_UNIQUE
            };
        }
    } else if unit.has(flags::PERCEUS_CTOR) && bound > 0 {
        states[0] = STATE_MAYBE_UNIQUE;
    }
    if unit.borrow_args != 0 {
        for k in 0..8usize {
            if (unit.borrow_args & (1 << k)) != 0 && 1 + k < bound {
                states[1 + k] = STATE_BORROWED_PARAM;
            }
        }
    }

    // Pre-collect Gosub sites (`pc -> gosub_index`, `gosub_index -> pc + 1`) so `Ret`
    // propagates abstract states along exact return-address registers (and soundly falls
    // back to all PCs if an arbitrary `int32` ever reaches `Ret`).
    let mut gosub_returns: Vec<usize> = Vec::new();
    let mut gosub_index_at: Vec<u32> = if has_ret {
        vec![u32::MAX; len]
    } else {
        Vec::new()
    };
    if has_ret {
        for (pc, insn) in unit.code.iter().enumerate() {
            if insn.op == Opcode::Gosub && pc + 1 < len {
                gosub_index_at[pc] = gosub_returns.len() as u32;
                gosub_returns.push(pc + 1);
            }
        }
    }
    let mut ret_states: Vec<u64> = if has_ret { vec![0; cells] } else { Vec::new() };
    let mut spill_ret_states: Vec<u64> = if has_ret { vec![0; len] } else { Vec::new() };
    let mut current_ret: Vec<u64> = if has_ret { vec![0; regs] } else { Vec::new() };
    if has_ret {
        ret_states[..bound].fill(RET_UNKNOWN);
    }

    let tree_borrow = (unit.perceus_flags & perceus_flags::TREE_BORROW) != 0;
    let mut changed = true;
    while changed {
        changed = false;
        for pc in 0..len {
            if !visited[pc] {
                continue;
            }
            let base = pc * regs;
            current.copy_from_slice(&states[base..base + regs]);
            let mut current_spill_ret = 0u64;
            if has_ret {
                current_ret.copy_from_slice(&ret_states[base..base + regs]);
                current_spill_ret = spill_ret_states[pc];
            }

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
                        let joined = join_state(states[tbase + r], incoming, tree_borrow);
                        if joined != states[tbase + r] {
                            states[tbase + r] = joined;
                            h_changed = true;
                        }
                    }
                    if has_ret {
                        for r in 0..regs {
                            let incoming_ret = if r == handler.register as usize {
                                RET_UNKNOWN
                            } else {
                                current_ret[r]
                            };
                            let joined_ret = ret_states[tbase + r] | incoming_ret;
                            if joined_ret != ret_states[tbase + r] {
                                ret_states[tbase + r] = joined_ret;
                                h_changed = true;
                            }
                        }
                        let joined_spill = spill_ret_states[t] | current_spill_ret;
                        if joined_spill != spill_ret_states[t] {
                            spill_ret_states[t] = joined_spill;
                            h_changed = true;
                        }
                    }
                    if h_changed && t <= pc {
                        changed = true;
                    }
                }
            }

            step_ownership(unit, pc, &unit.code[pc], &mut current)?;
            if has_ret {
                step_ret_targets(
                    &unit.code[pc],
                    gosub_index_at[pc],
                    &mut current_ret,
                    &mut current_spill_ret,
                );
            }

            let mut merge = |target: usize, state: &[u8], ret_state: &[u64], spill_ret: u64| {
                if target >= len {
                    return;
                }
                let tbase = target * regs;
                let mut t_changed = !visited[target];
                visited[target] = true;
                for r in 0..regs {
                    let joined = join_state(states[tbase + r], state[r], tree_borrow);
                    if joined != states[tbase + r] {
                        states[tbase + r] = joined;
                        t_changed = true;
                    }
                }
                if has_ret {
                    for r in 0..regs {
                        let joined_ret = ret_states[tbase + r] | ret_state[r];
                        if joined_ret != ret_states[tbase + r] {
                            ret_states[tbase + r] = joined_ret;
                            t_changed = true;
                        }
                    }
                    let joined_spill = spill_ret_states[target] | spill_ret;
                    if joined_spill != spill_ret_states[target] {
                        spill_ret_states[target] = joined_spill;
                        t_changed = true;
                    }
                }
                if t_changed && target <= pc {
                    changed = true;
                }
            };

            let insn = unit.code[pc];
            match insn.op {
                Opcode::Jmp | Opcode::JmpBack => {
                    merge(insn.imm as usize, &current, &current_ret, current_spill_ret)
                }
                Opcode::Gosub => {
                    merge(insn.imm as usize, &current, &current_ret, current_spill_ret);
                }
                Opcode::Ret => {
                    let mask = current_ret[insn.a as usize];
                    if (mask & RET_UNKNOWN) != 0 {
                        for target in 0..len {
                            merge(target, &current, &current_ret, current_spill_ret);
                        }
                    } else {
                        let mut bits = mask & !(RET_UNKNOWN | RET_OVERFLOW_GOSUB);
                        while bits != 0 {
                            let idx = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            if let Some(&ret_pc) = gosub_returns.get(idx) {
                                merge(ret_pc, &current, &current_ret, current_spill_ret);
                            }
                        }
                        if (mask & RET_OVERFLOW_GOSUB) != 0 {
                            for &ret_pc in gosub_returns.iter().skip(62) {
                                merge(ret_pc, &current, &current_ret, current_spill_ret);
                            }
                        }
                    }
                }
                Opcode::ForInNext => {
                    // Exhausted enumeration falls through without writing `insn.a`.
                    if pc + 1 < len {
                        merge(pc + 1, &current, &current_ret, current_spill_ret);
                    }
                    // Non-exhausted enumeration writes the string key to `insn.a` and jumps to `imm`.
                    let mut taken = current.clone();
                    let dst = insn.a as usize;
                    if dst < taken.len() {
                        let was_bl = is_local_borrow_or_poison(taken[dst]);
                        taken[dst] = STATE_SAFE;
                        if was_bl && !taken.iter().any(|&s| is_local_borrow_or_poison(s)) {
                            for s in &mut taken {
                                if *s == STATE_UNIQUE_FROZEN {
                                    *s = STATE_MAYBE_UNIQUE;
                                }
                            }
                        }
                    }
                    if has_ret {
                        let mut taken_ret = current_ret.clone();
                        if dst < taken_ret.len() {
                            taken_ret[dst] = 0;
                        }
                        merge(insn.imm as usize, &taken, &taken_ret, current_spill_ret);
                    } else {
                        merge(insn.imm as usize, &taken, &current_ret, current_spill_ret);
                    }
                }
                Opcode::Return
                | Opcode::Throw
                | Opcode::ThrowConstAssign
                | Opcode::ThrowReference => {}
                _ => {
                    if insn.has_target() {
                        merge(insn.imm as usize, &current, &current_ret, current_spill_ret);
                    }
                    if pc + 1 < len {
                        merge(pc + 1, &current, &current_ret, current_spill_ret);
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

/// Bit 62: `Gosub` site at index `>= 62` in `gosub_returns`.
const RET_OVERFLOW_GOSUB: u64 = 1u64 << 62;
/// Bit 63: register may hold an arbitrary `int32` not originating from `Gosub`.
const RET_UNKNOWN: u64 = 1u64 << 63;

fn step_ret_targets(insn: &Insn, gosub_idx: u32, ret_mask: &mut [u64], spill_ret: &mut u64) {
    use Opcode as O;
    let a = insn.a as usize;
    let b = insn.b as usize;
    let c = insn.c as usize;
    if insn.op.format() == Format::Call {
        if b < ret_mask.len() {
            ret_mask[b..].fill(RET_UNKNOWN);
        }
        if a < ret_mask.len() {
            ret_mask[a] = RET_UNKNOWN;
        }
        return;
    }
    match insn.op {
        O::Gosub => {
            if a < ret_mask.len() {
                ret_mask[a] = if gosub_idx < 62 {
                    1u64 << gosub_idx
                } else {
                    RET_OVERFLOW_GOSUB
                };
            }
        }
        O::Mov | O::BorrowReg => {
            if a < ret_mask.len() && b < ret_mask.len() {
                ret_mask[a] = ret_mask[b];
            }
        }
        O::MoveUnique => {
            if a < ret_mask.len() && b < ret_mask.len() {
                let v = ret_mask[b];
                if a != b {
                    ret_mask[b] = 0;
                }
                ret_mask[a] = v;
            }
        }
        O::Swap => {
            if a < ret_mask.len() && b < ret_mask.len() {
                ret_mask.swap(a, b);
            }
        }
        O::StoreSlot => {
            if a < ret_mask.len() {
                *spill_ret |= ret_mask[a];
            }
        }
        O::LoadSlot => {
            if a < ret_mask.len() {
                ret_mask[a] = *spill_ret;
            }
        }
        O::LoadUndefined
        | O::LoadNull
        | O::LoadTrue
        | O::LoadFalse
        | O::LoadEmpty
        | O::DropReg
        | O::NewObjectLit
        | O::NewObject
        | O::NewArray
        | O::NewArrayK
        | O::NewPackedStruct
        | O::NewRegExp
        | O::MakeClosure
        | O::ConcatN => {
            if a < ret_mask.len() {
                ret_mask[a] = 0;
            }
        }
        O::ReuseObjectLit
        | O::ReuseSpreadLit
        | O::ReusePackedStruct
        | O::ReuseArrayWith
        | O::ReuseArrayOp => {
            if b < ret_mask.len() {
                ret_mask[b] = 0;
            }
            if a < ret_mask.len() {
                ret_mask[a] = 0;
            }
        }
        O::TakeUniqueSlot | O::TakeUniqueElem => {
            if b < ret_mask.len() {
                ret_mask[b] = 0;
            }
            if a < ret_mask.len() {
                ret_mask[a] = RET_UNKNOWN;
            }
        }
        O::EscapeReg
        | O::CheckInit
        | O::CheckCellInit
        | O::CheckCtor
        | O::FinishObjectLit
        | O::InitField
        | O::SetPackedSlot
        | O::Jmp
        | O::JmpBack
        | O::InitialYield
        | O::AsyncStart
        | O::Return
        | O::Ret
        | O::ForInNext
        | O::SetField
        | O::DefineField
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
        | O::ClearCell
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
        | O::Throw => {}
        #[cfg(feature = "f32")]
        O::SetF32Elem => {}
        O::AppendSpread => {
            if b < ret_mask.len() {
                ret_mask[b] = RET_UNKNOWN;
            }
        }
        O::IterStart | O::IterStartAsync => {
            for off in 0..3 {
                if a + off < ret_mask.len() {
                    ret_mask[a + off] = 0;
                }
            }
        }
        O::IterNext | O::IterResult => {
            if a < ret_mask.len() {
                ret_mask[a] = RET_UNKNOWN;
            }
            if c < ret_mask.len() {
                ret_mask[c] = 0;
            }
        }
        O::IterCall | O::Yield | O::YieldStar => {
            if a < ret_mask.len() {
                ret_mask[a] = RET_UNKNOWN;
            }
            if a + 1 < ret_mask.len() {
                ret_mask[a + 1] = 0;
            }
        }
        O::MakeClass => {
            if a < ret_mask.len() {
                ret_mask[a] = 0;
            }
            if b < ret_mask.len() {
                ret_mask[b] = 0;
            }
        }
        _ => {
            if !insn.has_target() && a < ret_mask.len() {
                ret_mask[a] = RET_UNKNOWN;
            }
        }
    }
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
        if state[r] > STATE_SAFE {
            fail(at, E::UnescapedUnique(r as u32))
        } else {
            Ok(())
        }
    };
    let check_safe_or_borrowed = |state: &[u8], r: usize| -> Result<(), ValidateError> {
        if matches!(
            state[r],
            STATE_PRIMITIVE
                | STATE_SAFE
                | STATE_BORROWED_PARAM
                | STATE_BORROWED_LOCAL
                | STATE_BORROWED_TREE
        ) {
            Ok(())
        } else {
            fail(at, E::UnescapedUnique(r as u32))
        }
    };
    let check_not_poison = |state: &[u8], r: usize| -> Result<(), ValidateError> {
        if state[r] >= STATE_CLOBBERED {
            fail(at, E::UnescapedUnique(r as u32))
        } else {
            Ok(())
        }
    };
    let check_no_borrowed_local = |state: &[u8], skip: usize| -> Result<(), ValidateError> {
        for (r, &s) in state.iter().enumerate() {
            if r != skip && is_local_borrow_or_poison(s) {
                return fail(at, E::UnescapedUnique(r as u32));
            }
        }
        Ok(())
    };
    let maybe_unfreeze = |state: &mut [u8]| {
        if !state.iter().any(|&s| is_local_borrow_or_poison(s)) {
            for s in state.iter_mut() {
                if *s == STATE_UNIQUE_FROZEN {
                    *s = STATE_MAYBE_UNIQUE;
                }
            }
        }
    };
    let set = |state: &mut [u8], r: u8, s: u8| {
        if (r as usize) < state.len() {
            let was_borrowed_local = is_local_borrow_or_poison(state[r as usize]);
            state[r as usize] = s;
            if was_borrowed_local && !is_local_borrow_or_poison(s) {
                maybe_unfreeze(state);
            }
        }
    };

    match insn.op {
        // ---- Perceus ownership primitives ----
        O::MoveUnique => {
            let src = state[insn.b as usize];
            if src == STATE_UNIQUE_FROZEN || src >= STATE_BORROWED_PARAM {
                return fail(at, E::UnescapedUnique(insn.b as u32));
            }
            if is_parent_or_tree(src) {
                check_no_borrowed_local(state, insn.b as usize)?;
            }
            if insn.a != insn.b {
                set(state, insn.b, STATE_PRIMITIVE);
            }
            set(state, insn.a, src);
        }
        O::BorrowReg => {
            if is_parent_or_tree(state[insn.a as usize]) {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            let src = state[insn.b as usize];
            match src {
                STATE_PRIMITIVE | STATE_SAFE => {
                    set(state, insn.a, src);
                }
                STATE_BORROWED_PARAM | STATE_BORROWED_LOCAL | STATE_BORROWED_TREE => {
                    if insn.a == 1 && unit.has(flags::PERCEUS_UNIQUE) {
                        return fail(at, E::UnescapedUnique(insn.a as u32));
                    }
                    set(state, insn.a, src);
                }
                STATE_MAYBE_UNIQUE | STATE_UNIQUE_FROZEN => {
                    if insn.a == insn.b || (insn.a == 1 && unit.has(flags::PERCEUS_UNIQUE)) {
                        return fail(at, E::UnescapedUnique(insn.b as u32));
                    }
                    state[insn.b as usize] = STATE_UNIQUE_FROZEN;
                    set(state, insn.a, STATE_BORROWED_LOCAL);
                }
                STATE_UNIQUE_PARENT | STATE_UNIQUE_TREE => {
                    if insn.a == insn.b || (insn.a == 1 && unit.has(flags::PERCEUS_UNIQUE)) {
                        return fail(at, E::UnescapedUnique(insn.b as u32));
                    }
                    set(state, insn.a, STATE_BORROWED_TREE);
                }
                _ => return fail(at, E::UnescapedUnique(insn.b as u32)),
            }
        }
        O::ToObject => {
            let src = state[insn.b as usize];
            match src {
                STATE_PRIMITIVE | STATE_SAFE => {
                    set(state, insn.a, STATE_SAFE);
                }
                STATE_BORROWED_PARAM => {
                    if insn.a == 1 && unit.has(flags::PERCEUS_UNIQUE) {
                        return fail(at, E::UnescapedUnique(insn.a as u32));
                    }
                    set(state, insn.a, STATE_BORROWED_PARAM);
                }
                STATE_BORROWED_LOCAL | STATE_BORROWED_TREE if insn.a == insn.b => {
                    set(state, insn.a, src);
                }
                STATE_MAYBE_UNIQUE | STATE_UNIQUE_FROZEN => {
                    if insn.a == insn.b || (insn.a == 1 && unit.has(flags::PERCEUS_UNIQUE)) {
                        return fail(at, E::UnescapedUnique(insn.b as u32));
                    }
                    state[insn.b as usize] = STATE_UNIQUE_FROZEN;
                    set(state, insn.a, STATE_BORROWED_LOCAL);
                }
                STATE_UNIQUE_PARENT | STATE_UNIQUE_TREE => {
                    if insn.a == insn.b || (insn.a == 1 && unit.has(flags::PERCEUS_UNIQUE)) {
                        return fail(at, E::UnescapedUnique(insn.b as u32));
                    }
                    set(state, insn.a, STATE_BORROWED_TREE);
                }
                _ => return fail(at, E::UnescapedUnique(insn.b as u32)),
            }
        }
        O::IsUniqueSpread | O::IsUniqueFieldSpread => {
            check_not_poison(state, insn.b as usize)?;
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::DropReg => {
            let s = state[insn.a as usize];
            if s == STATE_UNIQUE_FROZEN || s >= STATE_BORROWED_PARAM {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            if is_parent_or_tree(s) {
                check_no_borrowed_local(state, insn.a as usize)?;
            }
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::EscapeReg => {
            let s = state[insn.a as usize];
            if s == STATE_UNIQUE_FROZEN || s == STATE_BORROWED_PARAM || s >= STATE_CLOBBERED {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            if is_parent_or_tree(s) {
                check_no_borrowed_local(state, insn.a as usize)?;
            }
            if s >= STATE_MAYBE_UNIQUE {
                set(state, insn.a, STATE_SAFE);
            }
        }
        O::ReuseObjectLit | O::ReuseSpreadLit => {
            let count = (insn.imm >> 24) as usize;
            let tree = (insn.imm & REUSE_TREE_FLAG) != 0;
            let dst = insn.a as usize;
            let cand_state = state[insn.b as usize];
            let mut out_tree = insn.op == O::ReuseSpreadLit && cand_state == STATE_UNIQUE_TREE;
            if tree {
                if !matches!(
                    cand_state,
                    STATE_PRIMITIVE
                        | STATE_SAFE
                        | STATE_MAYBE_UNIQUE
                        | STATE_UNIQUE_PARENT
                        | STATE_UNIQUE_TREE
                ) {
                    return fail(at, E::UnescapedUnique(insn.b as u32));
                }
                if is_parent_or_tree(cand_state) {
                    check_no_borrowed_local(state, insn.b as usize)?;
                }
                for r in dst..dst + count {
                    let s = state[r];
                    if !matches!(
                        s,
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(r as u32));
                    }
                    if is_parent_or_tree(s) {
                        check_no_borrowed_local(state, r)?;
                        out_tree = true;
                    }
                }
                for slot in &mut state[dst..dst + count] {
                    if *slot >= STATE_MAYBE_UNIQUE {
                        *slot = STATE_PRIMITIVE;
                    }
                }
            } else {
                if cand_state > STATE_MAYBE_UNIQUE {
                    return fail(at, E::UnescapedUnique(insn.b as u32));
                }
                for r in dst..dst + count {
                    check_safe(state, r)?;
                }
            }
            set(state, insn.b, STATE_PRIMITIVE);
            set(
                state,
                insn.a,
                if !tree {
                    STATE_MAYBE_UNIQUE
                } else if out_tree {
                    STATE_UNIQUE_TREE
                } else {
                    STATE_UNIQUE_PARENT
                },
            );
        }
        O::NewPackedStruct => {
            let count = unit.packed_schemas[insn.imm as usize].keys.len();
            let first = insn.b as usize;
            if insn.c == 2 {
                let mut out_tree = false;
                for r in first..first + count {
                    let s = state[r];
                    if !matches!(
                        s,
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(r as u32));
                    }
                    if is_parent_or_tree(s) {
                        check_no_borrowed_local(state, r)?;
                        out_tree = true;
                    }
                }
                for slot in &mut state[first..first + count] {
                    if *slot >= STATE_MAYBE_UNIQUE {
                        *slot = STATE_PRIMITIVE;
                    }
                }
                set(
                    state,
                    insn.a,
                    if out_tree {
                        STATE_UNIQUE_TREE
                    } else {
                        STATE_UNIQUE_PARENT
                    },
                );
            } else {
                for r in first..first + count {
                    check_safe(state, r)?;
                }
                set(
                    state,
                    insn.a,
                    if insn.c == 1 {
                        STATE_MAYBE_UNIQUE
                    } else {
                        STATE_SAFE
                    },
                );
            }
        }
        O::ReusePackedStruct => {
            let count = unit.packed_schemas[insn.imm as usize].keys.len();
            let dst = insn.a as usize;
            let tree = (insn.c & 1) != 0;
            let cand_state = state[insn.b as usize];
            let mut out_tree = false;
            if tree {
                if !matches!(
                    cand_state,
                    STATE_PRIMITIVE
                        | STATE_SAFE
                        | STATE_MAYBE_UNIQUE
                        | STATE_UNIQUE_PARENT
                        | STATE_UNIQUE_TREE
                ) {
                    return fail(at, E::UnescapedUnique(insn.b as u32));
                }
                if is_parent_or_tree(cand_state) {
                    check_no_borrowed_local(state, insn.b as usize)?;
                }
                for r in dst..dst + count {
                    let s = state[r];
                    if !matches!(
                        s,
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(r as u32));
                    }
                    if is_parent_or_tree(s) {
                        check_no_borrowed_local(state, r)?;
                        out_tree = true;
                    }
                }
                for slot in &mut state[dst..dst + count] {
                    if *slot >= STATE_MAYBE_UNIQUE {
                        *slot = STATE_PRIMITIVE;
                    }
                }
            } else {
                if cand_state > STATE_MAYBE_UNIQUE {
                    return fail(at, E::UnescapedUnique(insn.b as u32));
                }
                for r in dst..dst + count {
                    check_safe(state, r)?;
                }
            }
            set(state, insn.b, STATE_PRIMITIVE);
            set(
                state,
                insn.a,
                if !tree {
                    STATE_MAYBE_UNIQUE
                } else if out_tree {
                    STATE_UNIQUE_TREE
                } else {
                    STATE_UNIQUE_PARENT
                },
            );
        }
        O::TakeUniqueSlot => {
            let parent = state[insn.b as usize];
            if !matches!(
                parent,
                STATE_PRIMITIVE
                    | STATE_SAFE
                    | STATE_MAYBE_UNIQUE
                    | STATE_UNIQUE_PARENT
                    | STATE_UNIQUE_TREE
            ) {
                return fail(at, E::UnescapedUnique(insn.b as u32));
            }
            if is_parent_or_tree(parent) {
                check_no_borrowed_local(state, insn.b as usize)?;
            }
            let out = if parent == STATE_UNIQUE_TREE {
                STATE_UNIQUE_TREE
            } else if parent == STATE_UNIQUE_PARENT || parent == STATE_MAYBE_UNIQUE {
                STATE_MAYBE_UNIQUE
            } else {
                STATE_SAFE
            };
            set(state, insn.a, out);
        }
        O::TakeUniqueElem => {
            let parent = state[insn.b as usize];
            if !matches!(
                parent,
                STATE_PRIMITIVE
                    | STATE_SAFE
                    | STATE_MAYBE_UNIQUE
                    | STATE_UNIQUE_PARENT
                    | STATE_UNIQUE_TREE
            ) {
                return fail(at, E::UnescapedUnique(insn.b as u32));
            }
            if is_parent_or_tree(parent) {
                check_no_borrowed_local(state, insn.b as usize)?;
            }
            check_safe(state, insn.c as usize)?;
            let out = if parent == STATE_UNIQUE_TREE {
                STATE_UNIQUE_TREE
            } else if parent == STATE_UNIQUE_PARENT || parent == STATE_MAYBE_UNIQUE {
                STATE_MAYBE_UNIQUE
            } else {
                STATE_SAFE
            };
            set(state, insn.a, out);
        }
        O::ReuseArrayWith => {
            let cand = state[insn.b as usize];
            if !matches!(
                cand,
                STATE_PRIMITIVE
                    | STATE_SAFE
                    | STATE_MAYBE_UNIQUE
                    | STATE_UNIQUE_PARENT
                    | STATE_UNIQUE_TREE
            ) {
                return fail(at, E::UnescapedUnique(insn.b as u32));
            }
            if is_parent_or_tree(cand) {
                check_no_borrowed_local(state, insn.b as usize)?;
            }
            check_safe(state, insn.c as usize)?;
            let val = state[insn.a as usize];
            if !matches!(
                val,
                STATE_PRIMITIVE
                    | STATE_SAFE
                    | STATE_MAYBE_UNIQUE
                    | STATE_UNIQUE_PARENT
                    | STATE_UNIQUE_TREE
            ) {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            if is_parent_or_tree(val) {
                check_no_borrowed_local(state, insn.a as usize)?;
            }
            set(state, insn.b, STATE_PRIMITIVE);
            set(state, insn.a, STATE_UNIQUE_TREE);
        }
        O::ReuseArrayOp => {
            let cand = state[insn.b as usize];
            if !matches!(
                cand,
                STATE_PRIMITIVE
                    | STATE_SAFE
                    | STATE_MAYBE_UNIQUE
                    | STATE_UNIQUE_PARENT
                    | STATE_UNIQUE_TREE
            ) {
                return fail(at, E::UnescapedUnique(insn.b as u32));
            }
            if is_parent_or_tree(cand) {
                check_no_borrowed_local(state, insn.b as usize)?;
            }
            match insn.imm {
                super::array_op::PUSH => {
                    let val = state[insn.a as usize];
                    if !matches!(
                        val,
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(insn.a as u32));
                    }
                    if is_parent_or_tree(val) {
                        check_no_borrowed_local(state, insn.a as usize)?;
                    }
                }
                super::array_op::POP => {
                    check_safe(state, insn.a as usize)?;
                }
                super::array_op::INSERT => {
                    check_safe(state, insn.c as usize)?;
                    let val = state[insn.a as usize];
                    if !matches!(
                        val,
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(insn.a as u32));
                    }
                    if is_parent_or_tree(val) {
                        check_no_borrowed_local(state, insn.a as usize)?;
                    }
                }
                super::array_op::REMOVE_AT | super::array_op::TRUNCATE | super::array_op::SWAP => {
                    check_safe(state, insn.c as usize)?;
                    check_safe(state, insn.a as usize)?;
                }
                _ => return fail(at, E::Flags),
            }
            set(state, insn.b, STATE_PRIMITIVE);
            set(state, insn.a, STATE_UNIQUE_TREE);
        }
        O::CallPerceus => {
            let method = (insn.imm & perceus_call::METHOD) != 0;
            if method {
                check_safe(state, insn.b as usize)?;
            }
            let callee = insn.b as usize + usize::from(method);
            check_safe(state, callee)?;
            let argc = insn.c as usize;
            let borrow_mask = (insn.imm & perceus_call::BORROW_MASK) as u8;
            let drop_mask =
                ((insn.imm & perceus_call::DROP_MASK) >> perceus_call::DROP_SHIFT) as u8;
            let borrow_only = (insn.imm & perceus_call::BORROW_ONLY) != 0;
            let tree_return = (insn.imm & perceus_call::TREE_RETURN) != 0;
            let linear_arg0 = !borrow_only && argc >= 1 && (borrow_mask & 1) == 0;
            for k in 0..argc {
                let r = callee + 1 + k;
                if k == 0 && linear_arg0 {
                    if !matches!(
                        state[r],
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(r as u32));
                    }
                    if is_parent_or_tree(state[r]) {
                        check_no_borrowed_local(state, r)?;
                    }
                } else if k < 8 && (drop_mask & (1 << k)) != 0 {
                    if !matches!(state[r], STATE_PRIMITIVE | STATE_SAFE | STATE_MAYBE_UNIQUE) {
                        return fail(at, E::UnescapedUnique(r as u32));
                    }
                } else if k < 8 && (borrow_mask & (1 << k)) != 0 {
                    check_safe_or_borrowed(state, r)?;
                } else {
                    check_safe(state, r)?;
                }
            }
            let unique_return = (insn.imm & perceus_call::UNIQUE_RETURN) != 0;
            state[insn.b as usize..].fill(STATE_CLOBBERED);
            maybe_unfreeze(state);
            set(
                state,
                insn.a,
                if borrow_only && !unique_return {
                    STATE_SAFE
                } else if !borrow_only && tree_return {
                    STATE_UNIQUE_TREE
                } else {
                    STATE_MAYBE_UNIQUE
                },
            );
        }
        O::NewPerceus => {
            let callee = insn.b as usize;
            let argc = insn.c as usize;
            for r in callee..(callee + 2 + argc) {
                check_safe(state, r)?;
            }
            state[callee..].fill(STATE_CLOBBERED);
            maybe_unfreeze(state);
            set(state, insn.a, STATE_MAYBE_UNIQUE);
        }

        // ---- Object literal, array, and tracked string construction ----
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
            let a = insn.a as usize;
            let b = insn.b as usize;
            if state[b] == STATE_MAYBE_UNIQUE {
                if a == b
                    || !matches!(
                        state[a],
                        STATE_MAYBE_UNIQUE | STATE_UNIQUE_PARENT | STATE_UNIQUE_TREE
                    )
                {
                    return fail(at, E::UnescapedUnique(insn.b as u32));
                }
                if state[a] == STATE_MAYBE_UNIQUE {
                    state[a] = STATE_UNIQUE_PARENT;
                }
                state[b] = STATE_BORROWED_LOCAL;
            } else {
                if state[a] == STATE_UNIQUE_FROZEN || state[a] >= STATE_BORROWED_PARAM {
                    return fail(at, E::UnescapedUnique(insn.a as u32));
                }
                check_safe(state, b)?;
            }
        }
        O::FinishObjectLit => {
            // Records only `ShapeId` in `IcStore`, preserving `a`'s ownership state.
        }
        O::NewArray => {
            let first = insn.b as usize;
            let count = insn.imm as usize;
            if insn.c == 2 {
                for r in first..first + count {
                    let s = state[r];
                    if !matches!(
                        s,
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(r as u32));
                    }
                    if is_parent_or_tree(s) {
                        check_no_borrowed_local(state, r)?;
                    }
                }
                for slot in &mut state[first..first + count] {
                    if *slot >= STATE_MAYBE_UNIQUE {
                        *slot = STATE_PRIMITIVE;
                    }
                }
                set(state, insn.a, STATE_UNIQUE_TREE);
            } else {
                for offset in 0..count {
                    check_safe(state, first + offset)?;
                }
                set(
                    state,
                    insn.a,
                    if insn.c != 0 {
                        STATE_MAYBE_UNIQUE
                    } else {
                        STATE_SAFE
                    },
                );
            }
        }
        O::ConcatN => {
            for offset in 0..(insn.imm as usize) {
                check_safe_or_borrowed(state, insn.b as usize + offset)?;
            }
            set(
                state,
                insn.a,
                if insn.c != 0 {
                    STATE_MAYBE_UNIQUE
                } else {
                    STATE_SAFE
                },
            );
        }
        O::Add => {
            check_safe_or_borrowed(state, insn.b as usize)?;
            check_safe_or_borrowed(state, insn.c as usize)?;
            set(state, insn.a, STATE_SAFE);
        }
        O::AddI => {
            check_safe_or_borrowed(state, insn.b as usize)?;
            set(state, insn.a, STATE_SAFE);
        }

        // ---- Moves and constants ----
        O::Mov => {
            check_safe(state, insn.b as usize)?;
            let src = state[insn.b as usize];
            set(state, insn.a, src);
        }
        O::Swap => {
            if (unit.has(flags::PERCEUS_UNIQUE) && (insn.a == 1 || insn.b == 1))
                || (unit.has(flags::PERCEUS_CTOR) && (insn.a == 0 || insn.b == 0))
            {
                check_safe(state, insn.a as usize)?;
                check_safe(state, insn.b as usize)?;
            } else {
                check_not_poison(state, insn.a as usize)?;
                check_not_poison(state, insn.b as usize)?;
            }
            state.swap(insn.a as usize, insn.b as usize);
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
        O::GetPackedSlot => {
            check_not_poison(state, insn.b as usize)?;
            let is_prim = (insn.c & 0x80) != 0;
            let recv = state[insn.b as usize];
            let out = if is_prim {
                STATE_SAFE
            } else if recv == STATE_UNIQUE_TREE
                || recv == STATE_BORROWED_TREE
                || (recv == STATE_BORROWED_PARAM
                    && (unit.perceus_flags & perceus_flags::TREE_BORROW != 0))
            {
                STATE_BORROWED_TREE
            } else if recv == STATE_UNIQUE_PARENT {
                STATE_BORROWED_LOCAL
            } else {
                STATE_SAFE
            };
            set(state, insn.a, out);
        }
        O::SetPackedSlot => {
            let recv = state[insn.a as usize];
            if !matches!(
                recv,
                STATE_PRIMITIVE
                    | STATE_SAFE
                    | STATE_MAYBE_UNIQUE
                    | STATE_UNIQUE_PARENT
                    | STATE_UNIQUE_TREE
            ) {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            if is_parent_or_tree(recv) {
                check_no_borrowed_local(state, insn.a as usize)?;
            }
            check_safe(state, insn.b as usize)?;
        }
        O::GetField => {
            // Receiver `b` may be any non-poison state (slow-path getters/Proxies
            // saturate `rc`). Loading from a depth-1 `UniqueParent` yields a leaf
            // `BorrowedLocal`; loading from `UniqueTree`, `BorrowedTree`, or a
            // `TREE_BORROW` `BorrowedParam` yields `BorrowedTree`.
            check_not_poison(state, insn.b as usize)?;
            let recv = state[insn.b as usize];
            let out = if recv == STATE_UNIQUE_TREE
                || recv == STATE_BORROWED_TREE
                || (recv == STATE_BORROWED_PARAM
                    && (unit.perceus_flags & perceus_flags::TREE_BORROW != 0))
            {
                STATE_BORROWED_TREE
            } else if recv == STATE_UNIQUE_PARENT {
                STATE_BORROWED_LOCAL
            } else {
                STATE_SAFE
            };
            set(state, insn.a, out);
        }
        O::GetElem => {
            check_not_poison(state, insn.b as usize)?;
            check_safe(state, insn.c as usize)?;
            let recv = state[insn.b as usize];
            let out = if recv == STATE_UNIQUE_TREE
                || recv == STATE_BORROWED_TREE
                || (recv == STATE_BORROWED_PARAM
                    && (unit.perceus_flags & perceus_flags::TREE_BORROW != 0))
            {
                STATE_BORROWED_TREE
            } else if recv == STATE_UNIQUE_PARENT {
                STATE_BORROWED_LOCAL
            } else {
                STATE_SAFE
            };
            set(state, insn.a, out);
        }
        O::SetField => {
            // Receiver `a` may be `MaybeUnique` (slow-path setters/Proxies
            // saturate `rc`); stored value `b` must be `Safe`.
            if state[insn.a as usize] > STATE_MAYBE_UNIQUE {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            check_safe(state, insn.b as usize)?;
        }
        O::InitFields => {
            // Class constructor field initializer: no-op when `fields == NONE`;
            // otherwise `vm::call` saturates `receiver` (`a`) before invoking.
            if state[insn.a as usize] > STATE_MAYBE_UNIQUE {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            check_safe(state, insn.b as usize)?;
        }
        #[cfg(feature = "f32")]
        O::GetF32Elem => {
            check_not_poison(state, insn.b as usize)?;
            check_safe(state, insn.c as usize)?;
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::SetElem => {
            // Receiver `a` may be `MaybeUnique`; key `b` and value `c` must be `Safe`.
            if state[insn.a as usize] > STATE_MAYBE_UNIQUE {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            check_safe(state, insn.b as usize)?;
            check_safe(state, insn.c as usize)?;
        }
        #[cfg(feature = "f32")]
        O::SetF32Elem => {
            if state[insn.a as usize] > STATE_MAYBE_UNIQUE {
                return fail(at, E::UnescapedUnique(insn.a as u32));
            }
            check_safe(state, insn.b as usize)?;
            check_safe(state, insn.c as usize)?;
        }
        O::TypeOf => {
            check_not_poison(state, insn.b as usize)?;
            set(state, insn.a, STATE_SAFE);
        }
        O::Not | O::IsUndefinedOrNull => {
            check_not_poison(state, insn.b as usize)?;
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::StrictEq | O::StrictNeq => {
            check_not_poison(state, insn.b as usize)?;
            check_not_poison(state, insn.c as usize)?;
            set(state, insn.a, STATE_PRIMITIVE);
        }
        O::JTrue
        | O::JFalse
        | O::JUndefinedOrNull
        | O::JEqI
        | O::JNeqI
        | O::JStrictEqI
        | O::JStrictNeqI => {
            check_not_poison(state, insn.a as usize)?;
        }
        O::JStrictEq | O::JStrictNeq => {
            check_not_poison(state, insn.a as usize)?;
            check_not_poison(state, insn.b as usize)?;
        }

        // ---- Returns ----
        O::Return => {
            if unit.has(flags::PERCEUS_UNIQUE) {
                let s = state[insn.a as usize];
                if unit.perceus_flags & perceus_flags::TREE_PARAM0 != 0 {
                    if !matches!(
                        s,
                        STATE_PRIMITIVE
                            | STATE_SAFE
                            | STATE_MAYBE_UNIQUE
                            | STATE_UNIQUE_PARENT
                            | STATE_UNIQUE_TREE
                    ) {
                        return fail(at, E::UnescapedUnique(insn.a as u32));
                    }
                    if is_parent_or_tree(s) {
                        check_no_borrowed_local(state, insn.a as usize)?;
                    }
                } else if s > STATE_MAYBE_UNIQUE {
                    return fail(at, E::UnescapedUnique(insn.a as u32));
                }
            } else if unit.has(flags::PERCEUS_CTOR) {
                if insn.a == 0 {
                    if state[0] > STATE_MAYBE_UNIQUE {
                        return fail(at, E::UnescapedUnique(0));
                    }
                } else {
                    check_safe(state, insn.a as usize)?;
                }
            } else {
                check_safe(state, insn.a as usize)?;
            }
        }
        O::Jmp | O::JmpBack | O::InitialYield | O::AsyncStart => {}
        O::Gosub => set(state, insn.a, STATE_PRIMITIVE),
        O::Ret => check_safe(state, insn.a as usize)?,
        O::ForInNext => check_safe(state, insn.b as usize)?,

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
                | Format::AChild => {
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
                        let count = if insn.op == O::PutSuperValue {
                            4
                        } else if insn.op == O::IterClose {
                            3
                        } else {
                            1
                        };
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
                    if insn.op == O::IterCloseThrow {
                        for offset in 0..3 {
                            if (insn.a as usize + offset) < state.len() {
                                check_safe(state, insn.a as usize + offset)?;
                            }
                        }
                    } else if (insn.op == O::MakeClass && insn.c != 0)
                        || matches!(
                            insn.op,
                            O::SetField
                                | O::DefineField
                                | O::StoreCell
                                | O::StoreSlot
                                | O::SetProto
                                | O::DefineMethod
                                | O::SetFunctionName
                                | O::InitFields
                                | O::RunStaticInit
                                | O::InitThis
                                | O::InitThisCell
                                | O::CheckDerivedReturn
                                | O::SetHomeObject
                                | O::CopyData
                                | O::PutRef
                        )
                    {
                        check_safe(state, insn.a as usize)?;
                    }
                    if matches!(insn.op, O::GetSuperValue | O::IterNextRaw) {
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
                Format::ABC | Format::ABCInt => {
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
                    if matches!(
                        insn.op,
                        O::IterNext | O::IterResult | O::IterCallNext | O::IterCall
                    ) {
                        for offset in 0..3 {
                            if (insn.b as usize + offset) < state.len() {
                                check_safe(state, insn.b as usize + offset)?;
                            }
                        }
                    } else {
                        check_safe(state, insn.b as usize)?;
                    }
                    if !matches!(insn.op, O::IterNext | O::IterResult) {
                        check_safe(state, insn.c as usize)?;
                    }
                }
                Format::ABRange => {
                    for offset in 0..(insn.imm as usize) {
                        check_safe(state, insn.b as usize + offset)?;
                    }
                }
                Format::Call => {
                    let operands = match insn.op {
                        O::Call => 1,
                        O::CallSpread | O::NewSpread => 3,
                        _ => 2,
                    };
                    for offset in 0..(operands + insn.c as usize) {
                        check_safe(state, insn.b as usize + offset)?;
                    }
                    state[insn.b as usize..].fill(STATE_CLOBBERED);
                    maybe_unfreeze(state);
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
                    | O::DeleteElem
                    | O::DeleteGlobal
                    | O::PrivateIn
                    | O::PrivateBrandIn
            ) || {
                #[cfg(feature = "f32")]
                {
                    matches!(insn.op, O::F32Unary | O::F32Binary | O::F32Cmp)
                }
                #[cfg(not(feature = "f32"))]
                {
                    false
                }
            };
            let out_state = if writes_primitive {
                STATE_PRIMITIVE
            } else {
                STATE_SAFE
            };
            match insn.op {
                O::SetField
                | O::DefineField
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
                | O::Throw => {}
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
                    if !insn.has_target() {
                        set(state, insn.a, out_state);
                    }
                }
            }
        }
    }
    Ok(())
}
