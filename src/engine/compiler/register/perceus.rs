//! Perceus ownership planning over stack bytecode (`DropReg`, `EscapeReg`,
//! `MoveUnique`, `BorrowReg`, `ReuseObjectLit`, `IsUniqueSpread`,
//! `ReuseSpreadLit`, `CallPerceus`, and `NewPerceus`).
//!
//! Identifies safe, high-frequency patterns that the core's publication
//! validator (`oxide_core::bytecode::validate`) independently verifies:
//!
//! 1. **Eager local drop (`DropReg`):** An uncaptured local holding an object
//!    literal (including single-level owned nested literals), a `new Class(...)`
//!    instance (`NewPerceus`), a temporary array literal (`NewArray c=1`), or a
//!    short-lived concatenated string (`ConcatN c=1`), whose reads are
//!    non-escaping (including destructuring and known read-only borrowed calls),
//!    is allocated with `rc = 1` and freed immediately at its last use
//!    (`!live_out`) or before overwrite.
//! 2. **Perceus constructor (`flags::PERCEUS_CTOR`):** A non-derived
//!    constructor whose `this` (`r0`) is only read/written via `GetField`/
//!    `PutField`/`GetElem`/`PutElem` and never escapes can receive `rc = 1`
//!    from `NewPerceus`.
//! 3. **Perceus reuse function (`flags::PERCEUS_UNIQUE` + `ReuseObjectLit` /
//!    `ReuseSpreadLit`):** A synchronous function whose first parameter `s`
//!    (`r1`) is inspected via non-escaping reads/destructuring/borrows and
//!    returned via a `1..=8`-field plain object literal or `{ ...s, ... }`
//!    spread delta literal at `s`'s last use reuses `s` in-place when
//!    `rc(s) == 1`.
//! 4. **Read-only borrowed parameters (`CodeUnit::borrow_args` + `BorrowReg`):**
//!    Formal parameters `0..8` that are only inspected via read-only operations
//!    (field/element reads, destructuring, nullish/strict-equality checks, or
//!    borrowed forwarding via `CallPerceus`) receive `STATE_BORROWED_PARAM`,
//!    letting callers pass `rc == 1` values without saturating `rc` to `255`.
//! 5. **Caller / loop linear ownership transfer (`MoveUnique` + `CallPerceus` /
//!    intra-procedural `ReuseObjectLit` / `ReuseSpreadLit`):** An uncaptured
//!    local `s` initialized from a tracked `1..=16`-field literal and updated
//!    via `1..=8`-field `ReuseObjectLit`, `{ ...s, ... }` `ReuseSpreadLit`, or
//!    any `s = f(s, ...)` call (including cross-module imports and dynamic
//!    dispatch, with VM fallback when the callee is not `PERCEUS_UNIQUE`)
//!    transfers `rc == 1` linearly without intermediate heap allocation.

use oxide_core::{FxHashMap, FxHashSet};

use super::analysis::Analysis;
use super::liveness::Liveness;
use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::UnlinkedFunction;
use crate::engine::code::function::metadata::{
    ClosureVariableName, ConstructorKind, EvalKind, FunctionKind,
};
use crate::engine::value::{JsString, PrimitiveValue};

/// Maximum operands fused into a single `ConcatN` (matches `register::CONCAT_OPERANDS`).
const MAX_CONCAT_OPERANDS: usize = 16;

/// Maximum fields lowered by `ReuseObjectLit` (`1..=8`) and override fields by
/// `ReuseSpreadLit` (`0..=8`).
const MAX_REUSE_FIELDS: usize = 8;

/// Maximum stack bytecode length for planning `borrow_args` on non-`PERCEUS_UNIQUE`
/// helper functions so giant scripts skip unnecessary fixpoint passes at compile time.
const MAX_BORROW_SCAN_LEN: usize = 512;

/// A plain object literal `{ k0: e0, ..., k_{N-1}: e_{N-1} }` (`1..=8` fields)
/// lowered into `ReuseObjectLit`.
#[derive(Clone, Debug)]
pub(super) struct ReuseLitPlan {
    /// Stack PCs of `Instruction::DefineField(k_i)` in literal order.
    pub(super) field_pcs: Vec<usize>,
    /// Constant indices of the string property names `[k0, ..., k_{N-1}]`.
    pub(super) keys: Vec<u32>,
    /// Source candidate to consume at `field_pcs.last()`.
    pub(super) candidate: ReuseCandidate,
}

/// An object spread delta update `{ ...s, k0: e0, ..., k_{K-1}: e_{K-1} }`
/// (`0..=8` override fields) lowered into `IsUniqueSpread` + `JFalse @slow` +
/// `ReuseSpreadLit`, with an ECMA-262 `CopyData` slow path.
#[derive(Clone, Debug)]
pub(super) struct ReuseSpreadPlan {
    /// Stack PC of `Instruction::CopyDataProperties`.
    pub(super) spread_pc: usize,
    /// Stack PCs of override `Instruction::DefineField(k_i)` in literal order.
    pub(super) field_pcs: Vec<usize>,
    /// Constant indices of the override string property names `[k0, ..., k_{K-1}]`.
    pub(super) keys: Vec<u32>,
    /// Final stack PC of the spread literal (`field_pcs.last()` or `spread_pc`).
    pub(super) last_pc: usize,
    /// Candidate register consumed (`Param0` or `Local(l)`).
    pub(super) candidate: ReuseCandidate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReuseCandidate {
    /// Parameter 0 (`r1` in the register window).
    Param0,
    /// Authored local `local`.
    Local(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PerceusSource {
    /// Formal parameter `index` (`r_{1 + index}`).
    Param(u16),
    /// Authored local `local`.
    Local(u16),
}

/// Call site `pc` (`Instruction::Call(argc)`) lowered as `MoveUnique`/`BorrowReg`
/// + `CallPerceus`.
#[derive(Clone, Debug, Default)]
pub(super) struct PerceusCallSite {
    /// Linearly consumed argument 0 (`MoveUnique`), if any.
    /// When `None`, `CallPerceus` runs in `BORROW_ONLY` mode (`dst` is `Safe`).
    pub(super) linear_arg0: Option<PerceusSource>,
    /// Read-only borrowed arguments `(arg_index, source)` (`0 <= arg_index < 8`).
    pub(super) borrowed_args: Vec<(u8, PerceusSource)>,
}

#[derive(Default)]
pub(super) struct PerceusPlan {
    /// Whether this unit sets `oxide_core::bytecode::flags::PERCEUS_UNIQUE`.
    pub(super) unit_perceus_unique: bool,
    /// Whether this unit sets `oxide_core::bytecode::flags::PERCEUS_CTOR`.
    pub(super) unit_perceus_ctor: bool,
    /// 8-bit mask of formal parameters verified as read-only borrowed (`CodeUnit::borrow_args`).
    pub(super) unit_borrow_args: u8,
    /// Stack PCs of `Instruction::Object` that allocate with `b = 1` (`MaybeUnique`).
    pub(super) tracked_object_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::DefineField` that transfer a tracked child
    /// object literal into its tracked parent without `EscapeReg`.
    pub(super) owned_child_init_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::Construct` lowered as `Opcode::NewPerceus`.
    pub(super) tracked_new_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::ArrayFrom` lowered as `Opcode::NewArray` (`c = 1`).
    pub(super) tracked_array_pcs: FxHashSet<usize>,
    /// Stack PCs of `Instruction::Add` lowered as `Opcode::ConcatN` (`c = 1`).
    pub(super) tracked_concat_pcs: FxHashSet<usize>,
    /// Map from a non-escaping use stack PC to an authored local to `DropReg` after it.
    pub(super) drop_after_use: FxHashMap<usize, u16>,
    /// Stack PCs of `PutLocal`/`SetLocal` before which the overwritten tracked
    /// local must be `DropReg`ped (when live-in on a skipped branch).
    pub(super) drop_before_put: FxHashSet<usize>,
    /// Stack PCs of `Instruction::Drop` ending `ToObject` destructuring of a
    /// tracked/borrowed object; emits `LoadUndefined` on the dropped temp so
    /// `UniqueFrozen` unfreezes back to `MaybeUnique`.
    pub(super) clear_temp_at_drop: FxHashSet<usize>,
    /// Stack PCs of `Instruction::Goto(to_obj_pc)` in a destructuring trampoline
    /// (`GetLocal/GetArg; Goto(ToObject)`); materializes the top stack entry via
    /// `BorrowReg` instead of `Mov`.
    pub(super) borrow_temp_at_goto: FxHashMap<usize, PerceusSource>,
    /// Map from `Instruction::Object` stack PC to its `ReuseLitPlan`.
    pub(super) reuse_literals: FxHashMap<usize, ReuseLitPlan>,
    /// Lookup from non-final `DefineField` PC to `(object_pc, field_index)`.
    pub(super) reuse_prefix_fields: FxHashMap<usize, (usize, usize)>,
    /// Lookup from final `DefineField` PC to `object_pc` of an active `ReuseLitPlan`.
    pub(super) reuse_final_fields: FxHashMap<usize, usize>,
    /// Map from `Instruction::Object` stack PC to its `ReuseSpreadPlan`.
    pub(super) reuse_spreads: FxHashMap<usize, ReuseSpreadPlan>,
    /// Stack PCs of `Instruction::Return` before which parameter 0 (`r1`) must be `DropReg`ped.
    pub(super) drop_param0_before_return: FxHashSet<usize>,
    /// Stack PCs of `Instruction::GetArg(0)` whose result escapes and needs `EscapeReg r1`.
    pub(super) escape_param0_at_get_arg: FxHashSet<usize>,
    /// Stack PCs of `Instruction::GetLocal(l)` where tracked local `l` escapes (`EscapeReg`).
    pub(super) escape_local_at_get: FxHashSet<usize>,
    /// Map from `Instruction::Call` stack PC to `PerceusCallSite`.
    pub(super) perceus_calls: FxHashMap<usize, PerceusCallSite>,
    /// Locals whose `GetLocal` pushes a `MaybeUnique` register until escaped or moved.
    pub(super) tracked_locals: FxHashSet<u16>,
}

/// Scans `pc` for an `N`-field plain data literal (`1 <= N <= max_fields`) with no
/// labels, spreads, computed keys, prototypes, or methods inside it.
fn scan_plain_reuse_literal(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
    max_fields: usize,
) -> Option<(Vec<usize>, Vec<u32>)> {
    let base = analysis.depth[pc]?;
    let code = function.code();
    let constants = function.constants();
    let mut field_pcs = Vec::with_capacity(max_fields);
    let mut keys = Vec::with_capacity(max_fields);

    for (next, insn) in code.iter().enumerate().skip(pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            break;
        }
        if analysis.label[next] {
            return None;
        }
        if depth == base + 2
            && let Instruction::DefineField(name) = *insn
        {
            if keys.contains(&name) || keys.len() >= max_fields {
                return None;
            }
            let Some(PrimitiveValue::String(s)) = constants.get(name as usize)?.as_primitive()
            else {
                return None;
            };
            if super::is_tagged_int_atom(s) {
                return None;
            }
            field_pcs.push(next);
            keys.push(name);
            continue;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            if matches!(
                insn,
                Instruction::DefineFieldComputed
                    | Instruction::DefineMethod { .. }
                    | Instruction::DefineMethodComputed { .. }
                    | Instruction::SetProto
                    | Instruction::CopyDataProperties
                    | Instruction::CopyDataPropertiesExcluded { .. }
            ) {
                return None;
            }
            break;
        }
    }

    if field_pcs.is_empty() || field_pcs.len() > max_fields {
        return None;
    }
    Some((field_pcs, keys))
}

/// Scans `pc` (`Instruction::Object`) for `{ ...candidate, k0: e0, ..., k_{K-1}: e_{K-1} }`
/// (`0 <= K <= max_overrides`) with straight-line override expressions suitable for
/// `IsUniqueSpread` + `ReuseSpreadLit` (and straight-line `@slow` re-lowering).
fn scan_spread_reuse_literal(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
    max_overrides: usize,
    candidate: ReuseCandidate,
) -> Option<ReuseSpreadPlan> {
    let code = function.code();
    let constants = function.constants();
    let base = analysis.depth[pc]?;
    let len = code.len();
    let fusible = |at: usize| at < len && analysis.depth[at].is_some() && !analysis.label[at];
    if !fusible(pc + 1) || !fusible(pc + 2) {
        return None;
    }
    let matches_cand = match (candidate, &code[pc + 1]) {
        (ReuseCandidate::Param0, Instruction::GetArg(0)) => true,
        (ReuseCandidate::Local(l), Instruction::GetLocal(x) | Instruction::GetLocalCheck(x))
            if *x == l =>
        {
            true
        }
        _ => false,
    };
    if !matches_cand || !matches!(code[pc + 2], Instruction::CopyDataProperties) {
        return None;
    }

    let source = match candidate {
        ReuseCandidate::Param0 => PerceusSource::Param(0),
        ReuseCandidate::Local(l) => PerceusSource::Local(l),
    };
    let mut field_pcs = Vec::with_capacity(max_overrides);
    let mut keys = Vec::with_capacity(max_overrides);

    for (next, insn) in code.iter().enumerate().skip(pc + 3) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            break;
        }
        if analysis.label[next] {
            return None;
        }
        if depth == base + 2
            && let Instruction::DefineField(name) = *insn
        {
            if keys.len() >= max_overrides {
                return None;
            }
            let Some(PrimitiveValue::String(s)) = constants.get(name as usize)?.as_primitive()
            else {
                return None;
            };
            if super::is_tagged_int_atom(s) {
                return None;
            }
            field_pcs.push(next);
            keys.push(name);
            continue;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            if matches!(
                insn,
                Instruction::DefineFieldComputed
                    | Instruction::DefineMethod { .. }
                    | Instruction::DefineMethodComputed { .. }
                    | Instruction::SetProto
                    | Instruction::CopyDataProperties
                    | Instruction::CopyDataPropertiesExcluded { .. }
            ) {
                return None;
            }
            break;
        }
        // Keep override expressions straight-line (no internal jumps, closures,
        // nested object/array/new literals, or mutations of `candidate`) so the
        // `@slow` ECMA-262 fallback can re-lower `(pc + 3)..=last_pc` directly.
        if insn_writes_source(insn, source)
            || matches!(
                insn,
                Instruction::Goto(_)
                    | Instruction::IfTrue(_)
                    | Instruction::IfFalse(_)
                    | Instruction::Gosub(_)
                    | Instruction::Ret
                    | Instruction::Catch(_)
                    | Instruction::DropCatch
                    | Instruction::NipCatch
                    | Instruction::FClosure(_)
                    | Instruction::Object
                    | Instruction::ArrayFrom(_)
                    | Instruction::Construct(_)
                    | Instruction::ConstructSuper(_)
                    | Instruction::DefineClass { .. }
                    | Instruction::ForInStart
                    | Instruction::ForOfStart
                    | Instruction::IteratorStart
                    | Instruction::ForAwaitOfStart
                    | Instruction::AsyncIteratorStart
                    | Instruction::InitialYield
                    | Instruction::Yield
                    | Instruction::YieldStar
                    | Instruction::AsyncYieldStar
                    | Instruction::Await
            )
        {
            return None;
        }
    }

    let last_pc = field_pcs.last().copied().unwrap_or(pc + 2);
    Some(ReuseSpreadPlan {
        spread_pc: pc + 2,
        field_pcs,
        keys,
        last_pc,
        candidate,
    })
}

/// Scans a plain literal starting at `pc` (`Instruction::Object`), returning
/// its `(field_define_pc, key_const)` pairs (`1..=16` distinct string keys).
fn scan_plain_literal_fields(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
) -> Option<Vec<(usize, u32)>> {
    let base = analysis.depth[pc]?;
    let code = function.code();
    let constants = function.constants();
    let mut fields = Vec::new();
    for (next, insn) in code.iter().enumerate().skip(pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            break;
        }
        if analysis.label[next] {
            return None;
        }
        if depth == base + 2
            && let Instruction::DefineField(name) = *insn
        {
            fields.push((next, name));
            if fields.len() > 16 {
                return None;
            }
            continue;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            if matches!(
                insn,
                Instruction::DefineFieldComputed
                    | Instruction::DefineMethod { .. }
                    | Instruction::DefineMethodComputed { .. }
                    | Instruction::SetProto
                    | Instruction::CopyDataProperties
                    | Instruction::CopyDataPropertiesExcluded { .. }
            ) {
                return None;
            }
            break;
        }
    }
    if fields.is_empty() {
        return None;
    }
    let mut seen = Vec::with_capacity(fields.len());
    for &(_, name) in &fields {
        let Some(PrimitiveValue::String(s)) = constants.get(name as usize)?.as_primitive() else {
            return None;
        };
        if super::is_tagged_int_atom(s) || seen.contains(&name) {
            return None;
        }
        seen.push(name);
    }
    Some(fields)
}

/// Scan any plain literal (`1..=16` distinct named fields) ending at `last_pc`.
fn scan_any_plain_literal_end(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
) -> Option<usize> {
    Some(scan_plain_literal_fields(function, analysis, pc)?.last()?.0)
}

/// Finds the start PC of an expression whose result sits at `target_depth`
/// after `end_pc` (walking backwards while `depth > target_depth` and crossing
/// no labels).
fn find_expr_start(analysis: &Analysis, end_pc: usize, target_depth: u32) -> Option<usize> {
    for pc in (0..=end_pc).rev() {
        let d = analysis.depth[pc]?;
        if d == target_depth {
            return Some(pc);
        }
        if d < target_depth || analysis.label[pc] {
            return None;
        }
    }
    None
}

/// Finds the instruction `use_pc > get_pc` that pops the stack value pushed at
/// `get_pc` (depth `base`), requiring no labels along `(get_pc + 1)..=use_pc`.
fn find_stack_consumer(
    code: &[Instruction],
    analysis: &Analysis,
    get_pc: usize,
) -> Option<(usize, u32)> {
    let base = analysis.depth[get_pc]?;
    for (next, insn) in code.iter().enumerate().skip(get_pc + 1) {
        if analysis.label[next] {
            return None;
        }
        let depth = analysis.depth[next]?;
        if depth <= base {
            return None;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            return Some((next, depth - base));
        }
    }
    None
}

/// Whether any instruction in `start..end` is a label or triggers
/// `Lowerer::materialize_all()`, which would copy a `Entry::Reg(r)` via `Mov`.
fn range_has_materialize(
    code: &[Instruction],
    analysis: &Analysis,
    start: usize,
    end: usize,
) -> bool {
    (start..end).any(|pc| {
        analysis.label[pc]
            || matches!(
                code[pc],
                Instruction::Goto(_)
                    | Instruction::IfTrue(_)
                    | Instruction::IfFalse(_)
                    | Instruction::Catch(_)
                    | Instruction::Gosub(_)
                    | Instruction::Yield
                    | Instruction::YieldStar
                    | Instruction::AsyncYieldStar
                    | Instruction::Await
            )
    })
}

/// Scans an object destructuring sequence starting at `to_obj_pc`
/// (`Instruction::ToObject`, depth `base`):
/// `ToObject; (GetField2 | GetArrayEl2 | value ops)*; Drop`
/// returning the `Drop` PC where the temporary borrow is cleared.
fn scan_object_destructure(
    code: &[Instruction],
    analysis: &Analysis,
    to_obj_pc: usize,
    source: PerceusSource,
) -> Option<usize> {
    let in_depth = analysis.depth[to_obj_pc]?;
    let obj_depth = in_depth.checked_sub(1)?;
    let mut drop_pc = None;
    let mut has_internal_label = false;

    for (next, insn) in code.iter().enumerate().skip(to_obj_pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= obj_depth {
            return None;
        }
        if analysis.label[next] {
            has_internal_label = true;
        }
        if insn_writes_source(insn, source)
            || matches!(
                insn,
                Instruction::Gosub(_)
                    | Instruction::Ret
                    | Instruction::Return
                    | Instruction::ReturnDerived(_)
                    | Instruction::InitialYield
                    | Instruction::Yield
                    | Instruction::YieldStar
                    | Instruction::AsyncYieldStar
                    | Instruction::Await
            )
        {
            return None;
        }
        if depth == obj_depth + 1 {
            match insn {
                Instruction::GetField2(_) => continue,
                Instruction::Drop => {
                    drop_pc = Some(next);
                    break;
                }
                _ => return None,
            }
        }
        if depth == obj_depth + 2 {
            if matches!(insn, Instruction::GetArrayEl2) {
                continue;
            }
            let (popped, _) = insn.stack_effect();
            if popped >= 2 {
                return None;
            }
        } else {
            let (popped, _) = insn.stack_effect();
            if popped as u32 >= depth - obj_depth {
                return None;
            }
        }
    }

    let drop_pc = drop_pc?;
    if has_internal_label {
        // Ensure every branch inside `(to_obj_pc + 1)..drop_pc` stays within
        // `(to_obj_pc + 1)..=drop_pc` and no external jump enters mid-destructure.
        for (pc, insn) in code.iter().enumerate() {
            if analysis.depth[pc].is_none() {
                continue;
            }
            let target = match *insn {
                Instruction::Goto(t)
                | Instruction::IfTrue(t)
                | Instruction::IfFalse(t)
                | Instruction::Gosub(t)
                | Instruction::Catch(t) => Some(t as usize),
                _ => None,
            };
            if let Some(t) = target {
                let src_inside = pc > to_obj_pc && pc < drop_pc;
                let dst_inside = t > to_obj_pc && t <= drop_pc;
                if src_inside != dst_inside {
                    return None;
                }
            }
        }
    }
    Some(drop_pc)
}

#[derive(Clone, Copy, Debug)]
enum NonEscapeUse {
    /// Simple single-consumer read (`GetField`, `GetArrayEl`, `StrictEq`, `TypeOf`, `IfTrue`, ...).
    Read {
        use_pc: usize,
        /// `None` for fused/branch consumers where a post-use drop cannot sit after the branch.
        drop_pc: Option<usize>,
        /// For `GetField` followed immediately by `GetField`, the chained `GetField` PC.
        chained_drop_pc: Option<usize>,
    },
    /// `ToObject; (GetField2 | GetArrayEl2 | ...)*; Drop` destructuring
    /// (directly or through the parser's `Goto(to_obj_pc)` trampoline).
    Destructure {
        goto_pc: Option<usize>,
        drop_pc: usize,
    },
    /// Direct argument `arg_idx` (`0..8`) to `Instruction::Call(argc)` (`1..=8`).
    BorrowCall { call_pc: usize, arg_idx: u8 },
}

/// Checks whether `target_pc` has exactly one jump/fallthrough predecessor
/// (the `Goto` at `goto_pc`).
fn is_sole_jump_target(
    code: &[Instruction],
    analysis: &Analysis,
    goto_pc: usize,
    target_pc: usize,
) -> bool {
    if target_pc > 0
        && analysis.depth[target_pc - 1].is_some()
        && !matches!(
            code[target_pc - 1],
            Instruction::Goto(_)
                | Instruction::Return
                | Instruction::ReturnDerived(_)
                | Instruction::Throw
                | Instruction::ThrowReadOnly(_)
                | Instruction::ThrowIteratorMissingThrow
                | Instruction::Ret
        )
    {
        return false;
    }
    let mut jump_preds = 0usize;
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        let target = match *insn {
            Instruction::Goto(t)
            | Instruction::IfTrue(t)
            | Instruction::IfFalse(t)
            | Instruction::Gosub(t)
            | Instruction::Catch(t) => Some(t as usize),
            _ => None,
        };
        if target == Some(target_pc) {
            if pc != goto_pc {
                return false;
            }
            jump_preds += 1;
        }
    }
    jump_preds == 1
}

/// Classifies a `GetLocal` / `GetArg` at `get_pc` as a non-escaping read,
/// object destructuring, or read-only borrowed call argument.
fn classify_non_escaping_use(
    code: &[Instruction],
    analysis: &Analysis,
    get_pc: usize,
    source: PerceusSource,
    allow_writes: bool,
    allow_dup_get_field: bool,
) -> Option<NonEscapeUse> {
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    // Direct `ToObject` destructuring.
    if fusible(get_pc + 1) && matches!(code[get_pc + 1], Instruction::ToObject) {
        let drop_pc = scan_object_destructure(code, analysis, get_pc + 1, source)?;
        return Some(NonEscapeUse::Destructure {
            goto_pc: None,
            drop_pc,
        });
    }

    // Trampoline `const { x, y } = s;` destructuring:
    // `Goto(rhs); to_obj_pc: ToObject; GetField2...; Drop; Goto(done); rhs: GetLocal/GetArg(s); Goto(to_obj_pc)`.
    if fusible(get_pc + 1)
        && let Instruction::Goto(target) = code[get_pc + 1]
    {
        let to_obj_pc = target as usize;
        let get_depth = analysis.depth[get_pc]?;
        if to_obj_pc < len
            && matches!(code[to_obj_pc], Instruction::ToObject)
            && analysis.depth[to_obj_pc] == Some(get_depth + 1)
            && is_sole_jump_target(code, analysis, get_pc + 1, to_obj_pc)
            && let Some(drop_pc) = scan_object_destructure(code, analysis, to_obj_pc, source)
        {
            return Some(NonEscapeUse::Destructure {
                goto_pc: Some(get_pc + 1),
                drop_pc,
            });
        }
    }

    // `Dup` on an `Entry::Reg` duplicates only the symbolic stack entry (zero
    // emitted `Mov`!) when both copies are consumed straight-line by read-only
    // ops without intervening `materialize_all()` or writes to `source`.
    if allow_dup_get_field && fusible(get_pc + 1) && matches!(code[get_pc + 1], Instruction::Dup) {
        let dup_base = analysis.depth[get_pc]?;
        // Walk from `get_pc + 2` verifying every consumer of slots `dup_base` and
        // `dup_base + 1` is read-only (`GetField`, `Drop`, `IsUndefinedOrNull`,
        // `StrictEq`, `StrictNeq`) and no `materialize_all()` intervenes.
        let mut live_copies = 2usize;
        for (next, insn) in code.iter().enumerate().skip(get_pc + 2) {
            if analysis.label[next]
                || insn_writes_source(insn, source)
                || range_has_materialize(code, analysis, next, next + 1)
            {
                return None;
            }
            let depth = analysis.depth[next]?;
            let top_copy_depth = dup_base + (live_copies as u32) - 1;
            if depth <= top_copy_depth {
                return None;
            }
            let (popped, _) = insn.stack_effect();
            if popped as u32 >= depth - top_copy_depth {
                let rel = depth - top_copy_depth;
                let ok = matches!(
                    (insn, rel),
                    (Instruction::GetField(_), 1)
                        | (Instruction::Drop, 1)
                        | (Instruction::TypeOf, 1)
                        | (Instruction::Not, 1)
                        | (Instruction::IsUndefinedOrNull, 1)
                        | (Instruction::StrictEq | Instruction::StrictNeq, 1 | 2)
                        | (Instruction::GetArrayEl, 2)
                );
                if !ok {
                    return None;
                }
                live_copies -= 1;
                if live_copies == 0 {
                    return Some(NonEscapeUse::Read {
                        use_pc: next,
                        drop_pc: Some(next),
                        chained_drop_pc: None,
                    });
                }
            }
        }
        return None;
    }

    let (use_pc, rel) = find_stack_consumer(code, analysis, get_pc)?;
    if range_has_materialize(code, analysis, get_pc + 1, use_pc)
        || ((get_pc + 1)..use_pc).any(|k| insn_writes_source(&code[k], source))
    {
        return None;
    }

    use Instruction as I;
    match (&code[use_pc], rel) {
        (I::GetField(_), 1) => {
            let chained = (fusible(use_pc + 1) && matches!(code[use_pc + 1], I::GetField(_)))
                .then_some(use_pc + 1);
            Some(NonEscapeUse::Read {
                use_pc,
                drop_pc: Some(use_pc),
                chained_drop_pc: chained,
            })
        }
        (I::GetArrayEl, 2)
        | (I::TypeOf, 1)
        | (I::Not, 1)
        | (I::StrictEq, 1 | 2)
        | (I::StrictNeq, 1 | 2) => Some(NonEscapeUse::Read {
            use_pc,
            drop_pc: Some(use_pc),
            chained_drop_pc: None,
        }),
        (I::PutField(_), 2) | (I::PutArrayEl, 3) if allow_writes => Some(NonEscapeUse::Read {
            use_pc,
            drop_pc: Some(use_pc),
            chained_drop_pc: None,
        }),
        (I::Insert3, 3)
            if allow_writes
                && fusible(use_pc + 1)
                && matches!(code[use_pc + 1], I::PutArrayEl)
                && fusible(use_pc + 2)
                && matches!(code[use_pc + 2], I::Drop) =>
        {
            Some(NonEscapeUse::Read {
                use_pc: use_pc + 1,
                drop_pc: Some(use_pc + 1),
                chained_drop_pc: None,
            })
        }
        (I::IsUndefinedOrNull, 1) => {
            let fused_jump = fusible(use_pc + 1) && matches!(code[use_pc + 1], I::IfTrue(_));
            Some(NonEscapeUse::Read {
                use_pc,
                drop_pc: (!fused_jump).then_some(use_pc),
                chained_drop_pc: None,
            })
        }
        (I::IfTrue(_) | I::IfFalse(_), 1) => Some(NonEscapeUse::Read {
            use_pc,
            drop_pc: None,
            chained_drop_pc: None,
        }),
        (I::Call(argc), rel) if (1..=8).contains(argc) && rel >= 1 && rel <= u32::from(*argc) => {
            let arg_idx = (u32::from(*argc) - rel) as u8;
            Some(NonEscapeUse::BorrowCall {
                call_pc: use_pc,
                arg_idx,
            })
        }
        _ => None,
    }
}

fn is_string_const(function: &UnlinkedFunction, index: u32) -> bool {
    matches!(
        function
            .constants()
            .get(index as usize)
            .and_then(|c| c.as_primitive()),
        Some(PrimitiveValue::String(_))
    )
}

fn is_plain_concat_push(function: &UnlinkedFunction, insn: &Instruction) -> bool {
    match *insn {
        Instruction::PushI32(_) => true,
        Instruction::PushConst(index) => function
            .constants()
            .get(index as usize)
            .is_some_and(|c| c.as_primitive().is_some()),
        _ => false,
    }
}

fn is_simple_push(insn: &Instruction) -> bool {
    matches!(
        *insn,
        Instruction::PushI32(_)
            | Instruction::PushConst(_)
            | Instruction::Undefined
            | Instruction::Null
            | Instruction::PushTrue
            | Instruction::PushFalse
            | Instruction::GetLocal(_)
            | Instruction::GetLocalCheck(_)
            | Instruction::GetArg(_)
    )
}

/// Checks if a `Call(argc)` site at `call_pc` can add a borrowed argument
/// `(arg_idx, source)` without colliding with `linear_arg0` or duplicating `arg_idx`.
fn can_merge_borrow_call(
    plan: &PerceusPlan,
    call_pc: usize,
    arg_idx: u8,
    source: PerceusSource,
) -> bool {
    if let Some(existing) = plan.perceus_calls.get(&call_pc) {
        if existing.linear_arg0 == Some(source) {
            return false;
        }
        if existing.linear_arg0.is_some() && arg_idx == 0 {
            return false;
        }
        if existing.borrowed_args.iter().any(|&(k, _)| k == arg_idx) {
            return false;
        }
    }
    true
}

fn merge_borrow_call(plan: &mut PerceusPlan, call_pc: usize, arg_idx: u8, source: PerceusSource) {
    let site = plan.perceus_calls.entry(call_pc).or_default();
    site.borrowed_args.push((arg_idx, source));
}

fn can_merge_linear_call(plan: &PerceusPlan, call_pc: usize, source: PerceusSource) -> bool {
    if let Some(existing) = plan.perceus_calls.get(&call_pc) {
        if existing.linear_arg0.is_some() {
            return false;
        }
        if existing
            .borrowed_args
            .iter()
            .any(|&(k, s)| k == 0 || s == source)
        {
            return false;
        }
    }
    true
}

fn merge_linear_call(plan: &mut PerceusPlan, call_pc: usize, source: PerceusSource) {
    let site = plan.perceus_calls.entry(call_pc).or_default();
    site.linear_arg0 = Some(source);
}

fn max_reuse_fields_for_window(temp_base: u32, max_depth: u32, no_spilled_temps: bool) -> usize {
    if !no_spilled_temps {
        return 2;
    }
    let avail = 255usize.saturating_sub((temp_base + max_depth) as usize);
    if avail >= 3 {
        avail.min(MAX_REUSE_FIELDS)
    } else {
        2
    }
}

fn max_spread_overrides_for_window(
    temp_base: u32,
    max_depth: u32,
    no_spilled_temps: bool,
) -> usize {
    if !no_spilled_temps {
        return 0;
    }
    let avail = 255usize.saturating_sub((temp_base + max_depth) as usize);
    avail.min(MAX_REUSE_FIELDS)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_function(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_locals: &[bool],
    captured_arguments: &[bool],
    window_locals: u32,
    temp_base: u32,
    no_spilled_temps: bool,
    coalesced_slot_of: &[u16],
    child_borrow_args: &[u8],
    known_borrow_names: &FxHashMap<JsString, u8>,
) -> PerceusPlan {
    let mut plan = PerceusPlan::default();
    let metadata = function.metadata();
    let code = function.code();

    // Bail out on eval, generator/async, derived constructor, spilled-temp units, or `arguments`/`rest`.
    if liveness.is_empty()
        || !no_spilled_temps
        || metadata.eval_kind != EvalKind::None
        || metadata.function_kind != FunctionKind::Normal
        || metadata.constructor_kind == ConstructorKind::Derived
        || code
            .iter()
            .any(|i| matches!(i, Instruction::Arguments(_) | Instruction::Rest(_)))
    {
        return plan;
    }

    let fusible =
        |pc: usize| pc < code.len() && analysis.depth[pc].is_some() && !analysis.label[pc];

    let max_reuse = max_reuse_fields_for_window(temp_base, analysis.max_depth, no_spilled_temps);
    let max_spread =
        max_spread_overrides_for_window(temp_base, analysis.max_depth, no_spilled_temps);

    // Track stack PC ranges belonging to planned spread literals so nested
    // Perceus plans don't attach double-lowered metadata inside `@slow` regions.
    let mut spread_ranges: Vec<std::ops::RangeInclusive<usize>> = Vec::new();

    // ---- 1. Check if this function qualifies as `PERCEUS_UNIQUE` reusing Param 0 ----
    let is_script_or_module =
        metadata.is_module || function.func_name().is_none() && metadata.argument_count == 0;
    if !is_script_or_module
        && metadata.argument_count >= 1
        && !captured_arguments.first().copied().unwrap_or(true)
    {
        try_plan_perceus_unique_param0(
            function,
            analysis,
            liveness,
            no_spilled_temps,
            max_reuse,
            max_spread,
            &mut spread_ranges,
            &mut plan,
        );
    }

    // ---- 1b. Check if this function qualifies as `PERCEUS_CTOR` (`this` never escapes) ----
    if !plan.unit_perceus_unique
        && !is_script_or_module
        && metadata.constructor_kind == ConstructorKind::Base
        && !metadata.class_private_brand
    {
        try_plan_perceus_ctor(function, analysis, &mut plan);
    }

    // ---- 1c. Plan read-only borrowed formal parameters (`CodeUnit::borrow_args`) ----
    if !is_script_or_module
        && metadata.argument_count >= 1
        && (plan.unit_perceus_unique || code.len() <= MAX_BORROW_SCAN_LEN)
    {
        try_plan_borrowed_params(
            function,
            analysis,
            liveness,
            captured_arguments,
            no_spilled_temps,
            &spread_ranges,
            &mut plan,
        );
    }

    // Identify locals/closure-vars in this function bound to known `borrow_args`
    // callees so one-shot `eager_drop_local`s can borrow without regressing V8 v7.
    let mut borrow_callee_locals: FxHashMap<u16, u8> = FxHashMap::default();
    let mut borrow_callee_closures: FxHashMap<u16, u8> = FxHashMap::default();
    let mut child_idx = 0usize;
    let mut child_borrow_by_const = vec![0u8; function.constants().len()];
    for (c_idx, constant) in function.constants().iter().enumerate() {
        if constant.as_child().is_some() {
            if let Some(&mask) = child_borrow_args.get(child_idx) {
                child_borrow_by_const[c_idx] = mask;
            }
            child_idx += 1;
        }
    }
    if plan.unit_borrow_args != 0 {
        if let Some(fn_name) = function.func_name() {
            for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
                if let ClosureVariableName::Constant(c) = cv.name
                    && matches!(
                        function.constants().get(c as usize).and_then(|v| v.as_primitive()),
                        Some(PrimitiveValue::String(s)) if s == fn_name
                    )
                {
                    borrow_callee_closures.insert(cv_idx as u16, plan.unit_borrow_args);
                }
            }
        }
        if let Some(fn_local) = metadata.function_name_local {
            borrow_callee_locals.insert(fn_local, plan.unit_borrow_args);
        }
    }
    if !known_borrow_names.is_empty() {
        for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
            if let ClosureVariableName::Constant(c) = cv.name
                && let Some(PrimitiveValue::String(s)) = function
                    .constants()
                    .get(c as usize)
                    .and_then(|v| v.as_primitive())
                && let Some(&mask) = known_borrow_names.get(s)
                && mask != 0
            {
                borrow_callee_closures.insert(cv_idx as u16, mask);
            }
        }
    }

    let local_count = usize::from(metadata.local_count);
    let mut local_writes = vec![0u32; local_count];
    let mut var_writes = vec![0u32; usize::from(metadata.closure_count)];
    for insn in code {
        match *insn {
            Instruction::PutLocal(x)
            | Instruction::InitializeLocal(x)
            | Instruction::SetLocal(x)
            | Instruction::PutLocalCheck(x)
            | Instruction::SetLocalCheck(x) => {
                if let Some(c) = local_writes.get_mut(usize::from(x)) {
                    *c += 1;
                }
            }
            Instruction::PutVar(x)
            | Instruction::PutVarInit(x)
            | Instruction::PutVarRef(x)
            | Instruction::InitializeVarRef(x)
            | Instruction::SetVarRef(x)
            | Instruction::PutVarRefCheck(x)
            | Instruction::InitializeModuleImportCollision(x)
            | Instruction::InitializeDerivedVarRef(x)
            | Instruction::DeleteVar(x)
            | Instruction::GlobalReference(x) => {
                if let Some(c) = var_writes.get_mut(usize::from(x)) {
                    *c += 1;
                }
            }
            _ => {}
        }
    }

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if let Instruction::FClosure(c_idx) = *insn {
            let mask = child_borrow_by_const
                .get(c_idx as usize)
                .copied()
                .unwrap_or(0);
            if mask == 0 {
                continue;
            }
            let next = if fusible(pc + 1) && matches!(code[pc + 1], Instruction::SetName(_)) {
                pc + 2
            } else {
                pc + 1
            };
            if fusible(next) {
                match code[next] {
                    Instruction::PutLocal(l) | Instruction::InitializeLocal(l) => {
                        if local_writes.get(usize::from(l)).copied() == Some(1) {
                            borrow_callee_locals.insert(l, mask);
                        }
                    }
                    Instruction::PutVar(cv)
                    | Instruction::PutVarInit(cv)
                    | Instruction::PutVarRef(cv)
                    | Instruction::InitializeVarRef(cv) => {
                        if var_writes.get(usize::from(cv)).copied() == Some(1) {
                            borrow_callee_closures.insert(cv, mask);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // ---- 2. Plan uncaptured window locals: Candidate A (DropReg) & Candidate C (Loop/Call Reuse) ----
    let mut obj_for_put: FxHashMap<usize, usize> = FxHashMap::default();
    let mut child_obj_for_field: FxHashMap<usize, usize> = FxHashMap::default();
    let mut spread_obj_for_put: FxHashMap<usize, usize> = FxHashMap::default();
    let mut new_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut array_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut concat_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut candidate_locals: Vec<u16> = Vec::new();
    let mut seen_cand: FxHashSet<u16> = FxHashSet::default();

    let consuming_target = |store_pc: usize| -> Option<u16> {
        if !fusible(store_pc) {
            return None;
        }
        match code[store_pc] {
            Instruction::PutLocal(l)
            | Instruction::InitializeLocal(l)
            | Instruction::PutLocalCheck(l) => Some(l),
            Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)
                if fusible(store_pc + 1) && matches!(code[store_pc + 1], Instruction::Drop) =>
            {
                Some(l)
            }
            _ => None,
        }
    };

    let mut add_cand = |l: u16| {
        if usize::from(l) < local_count && seen_cand.insert(l) {
            candidate_locals.push(l);
        }
    };

    let in_spread = |pc: usize, ranges: &[std::ops::RangeInclusive<usize>]| {
        ranges.iter().any(|r| r.contains(&pc))
    };

    let mut skip_add_until = 0usize;
    for (pc, insn) in code.iter().enumerate() {
        let Some(depth) = analysis.depth[pc] else {
            continue;
        };
        if in_spread(pc, &spread_ranges) {
            continue;
        }
        match *insn {
            Instruction::Object
                if !plan.reuse_literals.contains_key(&pc)
                    && !plan.reuse_spreads.contains_key(&pc) =>
            {
                if let Some(last_pc) = scan_any_plain_literal_end(function, analysis, pc)
                    && fusible(last_pc + 1)
                {
                    let next_pc = last_pc + 1;
                    if matches!(code[next_pc], Instruction::DefineField(_)) {
                        child_obj_for_field.insert(next_pc, pc);
                    } else if let Some(l) = consuming_target(next_pc) {
                        obj_for_put.insert(next_pc, pc);
                        add_cand(l);
                    }
                } else if max_spread > 0
                    && fusible(pc + 1)
                    && fusible(pc + 2)
                    && matches!(code[pc + 2], Instruction::CopyDataProperties)
                    && let Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) = code[pc + 1]
                    && let Some(sp) = scan_spread_reuse_literal(
                        function,
                        analysis,
                        pc,
                        max_spread,
                        ReuseCandidate::Local(l),
                    )
                    && fusible(sp.last_pc + 1)
                    && consuming_target(sp.last_pc + 1) == Some(l)
                {
                    spread_obj_for_put.insert(sp.last_pc + 1, pc);
                    add_cand(l);
                }
            }
            Instruction::Construct(argc) if no_spilled_temps && argc <= 16 => {
                let store_pc = pc + 1;
                if let Some(l) = consuming_target(store_pc)
                    && let Some(base) = depth.checked_sub(2 + u32::from(argc))
                    && let Some(start_pc) = find_expr_start(analysis, pc, base)
                {
                    new_for_put.insert(store_pc, (pc, start_pc));
                    add_cand(l);
                }
            }
            Instruction::ArrayFrom(count) if no_spilled_temps && count <= 32 => {
                let store_pc = pc + 1;
                if let Some(l) = consuming_target(store_pc)
                    && let Some(base) = depth.checked_sub(u32::from(count))
                    && let Some(start_pc) = find_expr_start(analysis, pc, base)
                {
                    array_for_put.insert(store_pc, (pc, start_pc));
                    add_cand(l);
                }
            }
            Instruction::Add if no_spilled_temps && pc >= skip_add_until && fusible(pc) => {
                let right_is_str = pc >= 1
                    && matches!(code[pc - 1], Instruction::PushConst(c) if is_string_const(function, c));
                let left_is_str = pc >= 2
                    && fusible(pc - 1)
                    && is_simple_push(&code[pc - 1])
                    && matches!(code[pc - 2], Instruction::PushConst(c) if is_string_const(function, c));
                if right_is_str || left_is_str {
                    let room = (255usize.saturating_sub(temp_base as usize))
                        .saturating_sub(depth as usize);
                    let mut extra = 0usize;
                    let mut at = pc + 1;
                    while extra < room.min(MAX_CONCAT_OPERANDS - 2)
                        && fusible(at)
                        && fusible(at + 1)
                        && is_plain_concat_push(function, &code[at])
                        && matches!(code[at + 1], Instruction::Add)
                    {
                        extra += 1;
                        at += 2;
                    }
                    let last_add = pc + 2 * extra;
                    skip_add_until = last_add + 1;
                    let store_pc = last_add + 1;
                    if let Some(l) = consuming_target(store_pc)
                        && let Some(base) = depth.checked_sub(2)
                        && let Some(start_pc) = find_expr_start(analysis, pc, base)
                    {
                        concat_for_put.insert(store_pc, (pc, start_pc));
                        add_cand(l);
                    }
                }
            }
            _ => {}
        }
    }

    if candidate_locals.is_empty() {
        return plan;
    }

    // Count how many authored locals map to each physical slot. Non-lexical
    // (`var`) locals require an unshared slot; lexical (`let`/`const`) locals
    // only coalesce with other lexical locals whose live ranges are strictly
    // disjoint (each overwritten before read), so we allow at most one tracked
    // local per physical slot.
    let mut slot_share_count = vec![0u16; local_count + 1];
    for &s in coalesced_slot_of {
        if (s as usize) < slot_share_count.len() {
            slot_share_count[s as usize] += 1;
        }
    }
    let mut tracked_phys_slots: FxHashSet<u16> = FxHashSet::default();
    let local_defs = function.local_definitions();

    let producers = LocalProducers {
        obj_for_put: &obj_for_put,
        child_obj_for_field: &child_obj_for_field,
        new_for_put: &new_for_put,
        array_for_put: &array_for_put,
        concat_for_put: &concat_for_put,
        borrow_callee_locals: &borrow_callee_locals,
        borrow_callee_closures: &borrow_callee_closures,
    };

    for local in candidate_locals {
        let local_idx = usize::from(local);
        if captured_locals.get(local_idx).copied().unwrap_or(true) {
            continue;
        }
        let Some(&phys_slot) = coalesced_slot_of.get(local_idx) else {
            continue;
        };
        let is_lexical = local_defs.get(local_idx).is_some_and(|d| d.is_lexical);
        if u32::from(phys_slot) >= window_locals
            || tracked_phys_slots.contains(&phys_slot)
            || (!is_lexical && slot_share_count[phys_slot as usize] != 1)
        {
            continue;
        }
        // Never track a local that is live across any enclosing `catch` handler.
        let any_catch_live = (0..code.len())
            .any(|pc| analysis.depth[pc].is_some() && liveness.is_local_catch_live(pc, local));
        if any_catch_live {
            continue;
        }

        // First try Candidate A: tracked eager-drop local (plain object literal /
        // nested literal / `new Class(...)` / array literal / string concat).
        if try_plan_eager_drop_local(
            function,
            analysis,
            liveness,
            local,
            no_spilled_temps,
            &spread_ranges,
            &producers,
            &mut plan,
        ) {
            tracked_phys_slots.insert(phys_slot);
            continue;
        }

        // Next try Candidate C: state local initialized by a plain literal and
        // updated via `ReuseObjectLit` (1..=8 fields), `ReuseSpreadLit` (`{ ...s, ... }`),
        // and/or `CallPerceus` (same-file, cross-module, or dynamic dispatch).
        if try_plan_state_reuse_local(
            function,
            analysis,
            liveness,
            local,
            no_spilled_temps,
            max_reuse,
            max_spread,
            &obj_for_put,
            &spread_obj_for_put,
            &mut spread_ranges,
            &mut plan,
        ) {
            tracked_phys_slots.insert(phys_slot);
        }
    }

    plan
}

struct LocalProducers<'a> {
    obj_for_put: &'a FxHashMap<usize, usize>,
    child_obj_for_field: &'a FxHashMap<usize, usize>,
    new_for_put: &'a FxHashMap<usize, (usize, usize)>,
    array_for_put: &'a FxHashMap<usize, (usize, usize)>,
    concat_for_put: &'a FxHashMap<usize, (usize, usize)>,
    borrow_callee_locals: &'a FxHashMap<u16, u8>,
    borrow_callee_closures: &'a FxHashMap<u16, u8>,
}

/// Checks whether a base constructor's `this` (`r0`) never escapes and is only
/// consumed by `GetField`, `PutField`, `GetArrayEl`, `PutArrayEl`, or `Return`.
fn try_plan_perceus_ctor(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    plan: &mut PerceusPlan,
) -> bool {
    if !analysis.catches.is_empty() {
        return false;
    }
    let code = function.code();
    let mut saw_this_write = false;
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        match *insn {
            Instruction::Gosub(_)
            | Instruction::InitialYield
            | Instruction::Yield
            | Instruction::YieldStar
            | Instruction::AsyncYieldStar
            | Instruction::Await
            | Instruction::InitDerivedConstructor => return false,
            Instruction::PushThis => {
                let Some((use_pc, rel)) = find_stack_consumer(code, analysis, pc) else {
                    return false;
                };
                match (&code[use_pc], rel) {
                    (Instruction::PutField(_), 2) => saw_this_write = true,
                    (Instruction::GetField(_), 1)
                    | (Instruction::GetArrayEl, 2)
                    | (Instruction::PutArrayEl, 3)
                    | (Instruction::CallClassInstanceInitializer, 2)
                    | (Instruction::Return, 1) => {}
                    _ => return false,
                }
            }
            _ => {}
        }
    }
    if !saw_this_write {
        return false;
    }
    plan.unit_perceus_ctor = true;
    true
}

#[allow(clippy::too_many_arguments)]
fn try_plan_perceus_unique_param0(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    no_spilled_temps: bool,
    max_reuse: usize,
    max_spread: usize,
    spread_ranges: &mut Vec<std::ops::RangeInclusive<usize>>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    // Parameter 0 must never be reassigned (`PutArg(0)`/`SetArg(0)`), catch-live,
    // or live across `Gosub`/`Yield`/`Await`/`NewTarget`.
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if liveness.is_arg_catch_live(pc, 0) {
            return false;
        }
        if matches!(
            insn,
            Instruction::PutArg(0)
                | Instruction::SetArg(0)
                | Instruction::PushNewTarget
                | Instruction::Gosub(_)
                | Instruction::InitialYield
                | Instruction::Yield
                | Instruction::YieldStar
                | Instruction::AsyncYieldStar
                | Instruction::Await
        ) {
            return false;
        }
    }

    // Find all `1..=max_reuse`-field plain literals and `{ ...s, ... }` spread
    // literals immediately followed by `Return` where param 0 is dead after.
    let mut reuse_lits = Vec::new();
    let mut reuse_spreads = Vec::new();
    let mut lit_ranges = Vec::new();
    let mut spread_get_pcs = FxHashSet::default();

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::Object) {
            if let Some((field_pcs, keys)) =
                scan_plain_reuse_literal(function, analysis, pc, max_reuse)
                && let Some(&last_f) = field_pcs.last()
                && fusible(last_f + 1)
                && matches!(code[last_f + 1], Instruction::Return)
                && !liveness.is_arg_live_out(last_f, 0)
            {
                reuse_lits.push((
                    pc,
                    ReuseLitPlan {
                        field_pcs,
                        keys,
                        candidate: ReuseCandidate::Param0,
                    },
                ));
                lit_ranges.push(pc..=last_f);
            } else if max_spread > 0
                && let Some(sp) = scan_spread_reuse_literal(
                    function,
                    analysis,
                    pc,
                    max_spread,
                    ReuseCandidate::Param0,
                )
                && fusible(sp.last_pc + 1)
                && matches!(code[sp.last_pc + 1], Instruction::Return)
                && !liveness.is_arg_live_out(sp.last_pc, 0)
            {
                spread_get_pcs.insert(pc + 1);
                lit_ranges.push(pc..=sp.last_pc);
                reuse_spreads.push((pc, sp));
            }
        }
    }

    if reuse_lits.is_empty() && reuse_spreads.is_empty() {
        return false;
    }

    // Verify every `GetArg(0)` is either:
    //  - consumed by a planned `ReuseSpreadPlan` (`...s`),
    //  - returned directly (`return s;`),
    //  - a non-escaping read / destructure / borrowed call argument, or
    //  - outside any reuse literal and dead-after (`!live_out`) -> `EscapeReg r1`.
    let mut saw_object_read = !reuse_spreads.is_empty();
    let mut escape_gets = FxHashSet::default();
    let mut clear_drops = Vec::new();
    let mut borrow_gotos = Vec::new();
    let mut borrow_calls = Vec::new();

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::GetArg(0)) {
            if spread_get_pcs.contains(&pc) {
                continue;
            }
            if fusible(pc + 1) && matches!(code[pc + 1], Instruction::Return) {
                continue;
            }
            let in_reuse_lit = lit_ranges.iter().any(|r| r.contains(&pc));
            if let Some(use_kind) =
                classify_non_escaping_use(code, analysis, pc, PerceusSource::Param(0), false, true)
            {
                match use_kind {
                    NonEscapeUse::Read { use_pc, .. } => {
                        if matches!(
                            code[use_pc],
                            Instruction::GetField(_) | Instruction::GetArrayEl
                        ) {
                            saw_object_read = true;
                        }
                        continue;
                    }
                    NonEscapeUse::Destructure { goto_pc, drop_pc } => {
                        if in_reuse_lit || (goto_pc.is_some() && !no_spilled_temps) {
                            return false;
                        }
                        saw_object_read = true;
                        if let Some(g_pc) = goto_pc {
                            borrow_gotos.push(g_pc);
                        }
                        clear_drops.push(drop_pc);
                        continue;
                    }
                    NonEscapeUse::BorrowCall { call_pc, arg_idx } => {
                        if in_reuse_lit || !no_spilled_temps {
                            return false;
                        }
                        if !can_merge_borrow_call(plan, call_pc, arg_idx, PerceusSource::Param(0)) {
                            return false;
                        }
                        saw_object_read = true;
                        borrow_calls.push((call_pc, arg_idx));
                        continue;
                    }
                }
            }
            if in_reuse_lit {
                return false;
            }
            escape_gets.insert(pc);
        }
    }

    // Only mark `PERCEUS_UNIQUE` when param 0 is actually inspected or spread as
    // an object (avoids tagging unrelated `function make(x) { return { a: x, b: 1 }; }`).
    if !saw_object_read {
        return false;
    }

    // For any `Return` NOT preceded by `GetArg(0)`, `ReuseObjectLit`, or `ReuseSpreadLit`,
    // emit `DropReg r1` before `Return` so an unreturned unique `s` is reclaimed immediately!
    let mut drop_returns = FxHashSet::default();
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::Return) {
            let from_get_arg0 =
                pc > 0 && fusible(pc) && matches!(code[pc - 1], Instruction::GetArg(0));
            let from_reuse = reuse_lits
                .iter()
                .any(|(_, rp)| rp.field_pcs.last().is_some_and(|&f| f + 1 == pc));
            let from_spread = reuse_spreads.iter().any(|(_, sp)| sp.last_pc + 1 == pc);
            if !from_get_arg0 && !from_reuse && !from_spread {
                drop_returns.insert(pc);
            }
        }
    }

    plan.unit_perceus_unique = true;
    plan.escape_param0_at_get_arg = escape_gets;
    plan.drop_param0_before_return = drop_returns;
    for d_pc in clear_drops {
        plan.clear_temp_at_drop.insert(d_pc);
    }
    for g_pc in borrow_gotos {
        plan.borrow_temp_at_goto
            .insert(g_pc, PerceusSource::Param(0));
    }
    for (call_pc, arg_idx) in borrow_calls {
        merge_borrow_call(plan, call_pc, arg_idx, PerceusSource::Param(0));
    }
    for (obj_pc, rp) in reuse_lits {
        let last_idx = rp.field_pcs.len() - 1;
        for (i, &f_pc) in rp.field_pcs[..last_idx].iter().enumerate() {
            plan.reuse_prefix_fields.insert(f_pc, (obj_pc, i));
        }
        plan.reuse_final_fields
            .insert(rp.field_pcs[last_idx], obj_pc);
        plan.reuse_literals.insert(obj_pc, rp);
    }
    for (obj_pc, sp) in reuse_spreads {
        spread_ranges.push(obj_pc..=sp.last_pc);
        plan.reuse_spreads.insert(obj_pc, sp);
    }
    true
}

/// Identifies formal parameters `0..min(argument_count, 8)` that are strictly
/// read-only borrowed (`CodeUnit::borrow_args`), allowing callers to pass
/// `rc == 1` objects via `CallPerceus` without saturating `rc` to `255`.
fn try_plan_borrowed_params(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_arguments: &[bool],
    no_spilled_temps: bool,
    spread_ranges: &[std::ops::RangeInclusive<usize>],
    plan: &mut PerceusPlan,
) {
    let code = function.code();
    let metadata = function.metadata();
    let arg_limit = usize::from(metadata.argument_count).min(8);

    // Bail out on suspension or `finally` (`Gosub`).
    if code.iter().any(|i| {
        matches!(
            i,
            Instruction::Gosub(_)
                | Instruction::InitialYield
                | Instruction::Yield
                | Instruction::YieldStar
                | Instruction::AsyncYieldStar
                | Instruction::Await
        )
    }) {
        return;
    }

    for arg_idx in 0..arg_limit {
        // Param 0 of a `PERCEUS_UNIQUE` function is linearly owned, not borrowed.
        if arg_idx == 0 && plan.unit_perceus_unique {
            continue;
        }
        if captured_arguments.get(arg_idx).copied().unwrap_or(true) {
            continue;
        }
        let arg_u16 = arg_idx as u16;
        let source = PerceusSource::Param(arg_u16);

        let mut ok = true;
        let mut saw_borrowable_read = false;
        let mut pending_drops = Vec::new();
        let mut pending_gotos = Vec::new();
        let mut pending_calls = Vec::new();

        for (pc, insn) in code.iter().enumerate() {
            if analysis.depth[pc].is_none() {
                continue;
            }
            if liveness.is_arg_catch_live(pc, arg_u16) {
                ok = false;
                break;
            }
            if matches!(insn, Instruction::PutArg(a) | Instruction::SetArg(a) if *a == arg_u16) {
                ok = false;
                break;
            }
            if matches!(insn, Instruction::GetArg(a) if *a == arg_u16) {
                let in_spread = spread_ranges.iter().any(|r| r.contains(&pc));
                let Some(use_kind) =
                    classify_non_escaping_use(code, analysis, pc, source, false, true)
                else {
                    ok = false;
                    break;
                };
                match use_kind {
                    NonEscapeUse::Read { use_pc, .. } => {
                        if matches!(
                            code[use_pc],
                            Instruction::GetField(_)
                                | Instruction::GetArrayEl
                                | Instruction::IsUndefinedOrNull
                                | Instruction::StrictEq
                                | Instruction::StrictNeq
                        ) {
                            saw_borrowable_read = true;
                        }
                    }
                    NonEscapeUse::Destructure { goto_pc, drop_pc } => {
                        if in_spread || (goto_pc.is_some() && !no_spilled_temps) {
                            ok = false;
                            break;
                        }
                        saw_borrowable_read = true;
                        if let Some(g_pc) = goto_pc {
                            pending_gotos.push(g_pc);
                        }
                        pending_drops.push(drop_pc);
                    }
                    NonEscapeUse::BorrowCall {
                        call_pc,
                        arg_idx: call_arg,
                    } => {
                        if in_spread || !no_spilled_temps {
                            ok = false;
                            break;
                        }
                        if !can_merge_borrow_call(plan, call_pc, call_arg, source)
                            || pending_calls
                                .iter()
                                .any(|&(c, k)| c == call_pc && k == call_arg)
                        {
                            ok = false;
                            break;
                        }
                        saw_borrowable_read = true;
                        pending_calls.push((call_pc, call_arg));
                    }
                }
            }
        }

        if ok && saw_borrowable_read {
            plan.unit_borrow_args |= 1u8 << arg_idx;
            for d_pc in pending_drops {
                plan.clear_temp_at_drop.insert(d_pc);
            }
            for g_pc in pending_gotos {
                plan.borrow_temp_at_goto.insert(g_pc, source);
            }
            for (call_pc, call_arg) in pending_calls {
                merge_borrow_call(plan, call_pc, call_arg, source);
            }
        }
    }
}

/// Checks if the callee of `call_pc` (`Instruction::Call(argc)`) is a known
/// function in this tree whose `borrow_args` has bit `arg_idx` set.
fn known_callee_borrows_arg(
    code: &[Instruction],
    analysis: &Analysis,
    call_pc: usize,
    argc: u16,
    arg_idx: u8,
    borrow_callee_locals: &FxHashMap<u16, u8>,
    borrow_callee_closures: &FxHashMap<u16, u8>,
) -> bool {
    let Some(call_depth) = analysis.depth[call_pc] else {
        return false;
    };
    let Some(callee_depth) = call_depth.checked_sub(u32::from(argc) + 1) else {
        return false;
    };
    for pc in (0..call_pc).rev() {
        if analysis.label[pc + 1] {
            return false;
        }
        let Some(d) = analysis.depth[pc] else {
            return false;
        };
        if d == callee_depth {
            let mask = match code[pc] {
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                    borrow_callee_locals.get(&l).copied().unwrap_or(0)
                }
                Instruction::GetVar(cv)
                | Instruction::GetVarUndef(cv)
                | Instruction::GetVarRef(cv)
                | Instruction::GetVarRefCheck(cv) => {
                    borrow_callee_closures.get(&cv).copied().unwrap_or(0)
                }
                _ => 0,
            };
            return (mask & (1u8 << arg_idx)) != 0;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn try_plan_eager_drop_local(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    local: u16,
    no_spilled_temps: bool,
    spread_ranges: &[std::ops::RangeInclusive<usize>],
    producers: &LocalProducers<'_>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    let mut write_obj_pcs = Vec::new();
    let mut write_new_pcs = Vec::new();
    let mut write_array_pcs = Vec::new();
    let mut write_concat_pcs = Vec::new();
    let mut write_put_pcs = Vec::new();

    struct ReadUse {
        drop_pc: Option<usize>,
        chained_drop_pc: Option<usize>,
    }
    let mut reads = Vec::new();
    let mut clear_drops = Vec::new();
    let mut borrow_gotos = Vec::new();
    let mut borrow_calls = Vec::new();
    let source = PerceusSource::Local(local);

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        use Instruction as I;
        let is_consuming_put = matches!(
            *insn,
            I::PutLocal(l) | I::InitializeLocal(l) | I::PutLocalCheck(l) if l == local
        );
        let is_set_drop = matches!(
            *insn,
            I::SetLocal(l) | I::SetLocalCheck(l)
                if l == local && fusible(pc + 1) && matches!(code[pc + 1], I::Drop)
        );
        if is_consuming_put || is_set_drop {
            let end_check = if is_set_drop { pc + 1 } else { pc };
            let start_pc = if let Some(&obj_pc) = producers.obj_for_put.get(&pc) {
                write_obj_pcs.push(obj_pc);
                obj_pc
            } else if let Some(&(new_pc, start)) = producers.new_for_put.get(&pc) {
                write_new_pcs.push(new_pc);
                start
            } else if let Some(&(arr_pc, start)) = producers.array_for_put.get(&pc) {
                write_array_pcs.push(arr_pc);
                start
            } else if let Some(&(add_pc, start)) = producers.concat_for_put.get(&pc) {
                write_concat_pcs.push(add_pc);
                start
            } else {
                return false;
            };
            if (start_pc..=end_check).any(|k| liveness.is_local_catch_live(k, local))
                || (start_pc..pc).any(|k| insn_touches_local(&code[k], local))
            {
                return false;
            }
            write_put_pcs.push(pc);
            continue;
        }
        match *insn {
            I::SetLocal(l)
            | I::SetLocalCheck(l)
            | I::CloseLocal(l)
            | I::InitializeDerivedLocal(l)
            | I::InitializePrivateName(l)
            | I::InitializePrivateMethod(l)
            | I::InitializePrivateAccessor(l)
            | I::ReturnDerived(l)
                if l == local =>
            {
                return false;
            }
            I::GetLocal(l) | I::GetLocalCheck(l) if l == local => {
                if spread_ranges.iter().any(|r| r.contains(&pc)) {
                    return false;
                }
                let Some(use_kind) =
                    classify_non_escaping_use(code, analysis, pc, source, true, true)
                else {
                    return false;
                };
                match use_kind {
                    NonEscapeUse::Read {
                        drop_pc,
                        chained_drop_pc,
                        ..
                    } => {
                        reads.push(ReadUse {
                            drop_pc,
                            chained_drop_pc,
                        });
                    }
                    NonEscapeUse::Destructure { goto_pc, drop_pc } => {
                        if goto_pc.is_some() && !no_spilled_temps {
                            return false;
                        }
                        if let Some(g_pc) = goto_pc {
                            borrow_gotos.push(g_pc);
                        }
                        clear_drops.push(drop_pc);
                        reads.push(ReadUse {
                            drop_pc: Some(drop_pc),
                            chained_drop_pc: None,
                        });
                    }
                    NonEscapeUse::BorrowCall { call_pc, arg_idx } => {
                        let Instruction::Call(argc) = code[call_pc] else {
                            return false;
                        };
                        if !no_spilled_temps
                            || !known_callee_borrows_arg(
                                code,
                                analysis,
                                call_pc,
                                argc,
                                arg_idx,
                                producers.borrow_callee_locals,
                                producers.borrow_callee_closures,
                            )
                            || !can_merge_borrow_call(plan, call_pc, arg_idx, source)
                            || borrow_calls
                                .iter()
                                .any(|&(c, k)| c == call_pc && k == arg_idx)
                        {
                            return false;
                        }
                        borrow_calls.push((call_pc, arg_idx));
                        reads.push(ReadUse {
                            drop_pc: Some(call_pc),
                            chained_drop_pc: None,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    if write_put_pcs.is_empty() || reads.is_empty() {
        return false;
    }

    // Check whether all writes are plain object literals with direct nested
    // plain-literal children, and every read is a 2-step `local.a.b` chain so
    // `UniqueParent` + `BorrowedLocal` validates cleanly.
    let mut owned_children: Vec<(usize, usize)> = Vec::new();
    let only_plain_objs = !write_obj_pcs.is_empty()
        && write_new_pcs.is_empty()
        && write_array_pcs.is_empty()
        && write_concat_pcs.is_empty()
        && clear_drops.is_empty()
        && borrow_calls.is_empty();
    if only_plain_objs && reads.iter().all(|r| r.chained_drop_pc.is_some()) {
        for &obj_pc in &write_obj_pcs {
            if let Some(fields) = scan_plain_literal_fields(function, analysis, obj_pc) {
                for (field_pc, _) in fields {
                    if let Some(&child_obj_pc) = producers.child_obj_for_field.get(&field_pc)
                        && !plan.tracked_object_pcs.contains(&child_obj_pc)
                        && !plan.reuse_literals.contains_key(&child_obj_pc)
                        && !plan.reuse_spreads.contains_key(&child_obj_pc)
                    {
                        owned_children.push((field_pc, child_obj_pc));
                    }
                }
            }
        }
    }
    let use_chained = !owned_children.is_empty();

    let mut drops = Vec::new();
    let mut seen_drops: FxHashSet<usize> = FxHashSet::default();
    for r in &reads {
        let drop_pc = if use_chained {
            r.chained_drop_pc
        } else {
            r.drop_pc
        };
        if let Some(d_pc) = drop_pc
            && !liveness.is_local_live_out(d_pc, local)
            && seen_drops.insert(d_pc)
        {
            if plan.drop_after_use.contains_key(&d_pc) {
                return false;
            }
            drops.push(d_pc);
        }
    }
    if drops.is_empty() {
        return false;
    }

    // If any branch sits between a write and its drop, emit `DropReg` before
    // overwriting `local` so skipped branches don't leak across loop iterations.
    let mut conditional_puts = Vec::new();
    for &put_pc in &write_put_pcs {
        let next_drop = drops.iter().copied().filter(|&d| d > put_pc).min();
        let has_branch = match next_drop {
            Some(d) => ((put_pc + 1)..d).any(|k| {
                matches!(
                    code[k],
                    Instruction::IfTrue(_) | Instruction::IfFalse(_) | Instruction::Goto(_)
                )
            }),
            None => true,
        };
        if has_branch {
            conditional_puts.push(put_pc);
        }
    }

    for obj_pc in write_obj_pcs {
        plan.tracked_object_pcs.insert(obj_pc);
    }
    for (field_pc, child_obj_pc) in owned_children {
        plan.tracked_object_pcs.insert(child_obj_pc);
        plan.owned_child_init_pcs.insert(field_pc);
    }
    for new_pc in write_new_pcs {
        plan.tracked_new_pcs.insert(new_pc);
    }
    for arr_pc in write_array_pcs {
        plan.tracked_array_pcs.insert(arr_pc);
    }
    for add_pc in write_concat_pcs {
        plan.tracked_concat_pcs.insert(add_pc);
    }
    for d_pc in clear_drops {
        plan.clear_temp_at_drop.insert(d_pc);
    }
    for g_pc in borrow_gotos {
        plan.borrow_temp_at_goto.insert(g_pc, source);
    }
    for (call_pc, arg_idx) in borrow_calls {
        merge_borrow_call(plan, call_pc, arg_idx, source);
    }
    for d_pc in drops {
        plan.drop_after_use.insert(d_pc, local);
    }
    for put_pc in conditional_puts {
        plan.drop_before_put.insert(put_pc);
    }
    plan.tracked_locals.insert(local);
    true
}

#[allow(clippy::too_many_arguments)]
fn try_plan_state_reuse_local(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    local: u16,
    no_spilled_temps: bool,
    max_reuse: usize,
    max_spread: usize,
    obj_for_put: &FxHashMap<usize, usize>,
    spread_obj_for_put: &FxHashMap<usize, usize>,
    spread_ranges: &mut Vec<std::ops::RangeInclusive<usize>>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    let mut init_obj_pcs = Vec::new();
    let mut self_reuse_lits = Vec::new();
    let mut self_spread_lits = Vec::new();
    let mut linear_calls = Vec::new();
    let mut consumed_get_pcs = FxHashSet::default();
    let source = PerceusSource::Local(local);

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        let is_consuming_write = matches!(
            *insn,
            Instruction::PutLocal(l)
                | Instruction::InitializeLocal(l)
                | Instruction::PutLocalCheck(l)
                if l == local
        ) || matches!(
            *insn,
            Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)
                if l == local && fusible(pc + 1) && matches!(code[pc + 1], Instruction::Drop)
        );
        if is_consuming_write {
            let mut matched = false;

            // Case 1a: Preceded by a plain literal `{ ... }` ending at `pc - 1`.
            if pc > 0
                && fusible(pc)
                && let Some(&cand_obj) = obj_for_put.get(&pc)
                && !plan.reuse_literals.contains_key(&cand_obj)
                && !plan.reuse_spreads.contains_key(&cand_obj)
            {
                let catch_safe = !(cand_obj..=pc).any(|k| liveness.is_local_catch_live(k, local));
                let reads_local = ((cand_obj + 1)..pc).any(|k| {
                    matches!(
                        code[k],
                        Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local
                    )
                });
                let is_first_init = !reads_local
                    && !liveness.is_local_live_in(cand_obj, local)
                    && (matches!(*insn, Instruction::InitializeLocal(_))
                        || !(0..cand_obj).any(|k| {
                            analysis.depth[k].is_some() && insn_touches_local(&code[k], local)
                        }));
                if is_first_init && catch_safe {
                    init_obj_pcs.push(cand_obj);
                    matched = true;
                } else if let Some((field_pcs, keys)) =
                    scan_plain_reuse_literal(function, analysis, cand_obj, max_reuse)
                    && field_pcs.last() == Some(&(pc - 1))
                    && catch_safe
                {
                    self_reuse_lits.push((
                        cand_obj,
                        ReuseLitPlan {
                            field_pcs,
                            keys,
                            candidate: ReuseCandidate::Local(local),
                        },
                    ));
                    matched = true;
                }
            }

            // Case 1b: Preceded by a spread delta literal `{ ...local, k: v }`.
            if !matched
                && max_spread > 0
                && pc >= 3
                && fusible(pc)
                && let Some(&cand_obj) = spread_obj_for_put.get(&pc)
                && !plan.reuse_literals.contains_key(&cand_obj)
                && !plan.reuse_spreads.contains_key(&cand_obj)
                && let Some(sp) = scan_spread_reuse_literal(
                    function,
                    analysis,
                    cand_obj,
                    max_spread,
                    ReuseCandidate::Local(local),
                )
                && sp.last_pc == pc - 1
                && !(cand_obj..=pc).any(|k| liveness.is_local_catch_live(k, local))
            {
                consumed_get_pcs.insert(cand_obj + 1);
                self_spread_lits.push((cand_obj, sp));
                matched = true;
            }

            // Case 2: Preceded by `Call(argc)` (`1..=8`) with `local` passed linearly as arg 0
            // (supports same-file, cross-module imports, and dynamic dispatch; VM dynamically
            // checks `PERCEUS_UNIQUE` and safely saturates on fallback).
            if !matched
                && no_spilled_temps
                && pc >= 3
                && fusible(pc)
                && let Instruction::Call(argc) = code[pc - 1]
                && (1..=8).contains(&argc)
            {
                let call_pc = pc - 1;
                if !spread_ranges.iter().any(|r| r.contains(&call_pc))
                    && can_merge_linear_call(plan, call_pc, source)
                    && let Some(get_s_pc) =
                        find_perceus_call_arg0(code, analysis, call_pc, argc, local)
                    && !(get_s_pc..=pc).any(|k| liveness.is_local_catch_live(k, local))
                    && !((get_s_pc + 1)..pc).any(|k| insn_writes_source(&code[k], source))
                {
                    consumed_get_pcs.insert(get_s_pc);
                    linear_calls.push(call_pc);
                    matched = true;
                }
            }

            if !matched {
                return false;
            }
        } else if matches!(
            *insn,
            Instruction::SetLocal(l)
                | Instruction::SetLocalCheck(l)
                | Instruction::CloseLocal(l)
                | Instruction::InitializeDerivedLocal(l)
                | Instruction::InitializePrivateName(l)
                | Instruction::InitializePrivateMethod(l)
                | Instruction::InitializePrivateAccessor(l)
                | Instruction::ReturnDerived(l)
                if l == local
        ) {
            return false;
        }
    }

    if init_obj_pcs.is_empty()
        || (self_reuse_lits.is_empty() && self_spread_lits.is_empty() && linear_calls.is_empty())
    {
        return false;
    }

    let mut escape_gets = Vec::new();
    let mut clear_drops = Vec::new();
    let mut borrow_gotos = Vec::new();
    let mut borrow_calls = Vec::new();

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(*insn, Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local) {
            if consumed_get_pcs.contains(&pc) {
                continue;
            }
            let in_own_spread = self_spread_lits
                .iter()
                .any(|(start, sp)| (*start..=sp.last_pc).contains(&pc));
            let in_other_spread = spread_ranges.iter().any(|r| r.contains(&pc));
            if let Some(use_kind) =
                classify_non_escaping_use(code, analysis, pc, source, false, true)
            {
                match use_kind {
                    NonEscapeUse::Read { .. } => continue,
                    NonEscapeUse::Destructure { goto_pc, drop_pc } => {
                        if in_own_spread
                            || in_other_spread
                            || (goto_pc.is_some() && !no_spilled_temps)
                        {
                            return false;
                        }
                        if let Some(g_pc) = goto_pc {
                            borrow_gotos.push(g_pc);
                        }
                        clear_drops.push(drop_pc);
                        continue;
                    }
                    NonEscapeUse::BorrowCall { call_pc, arg_idx } => {
                        if in_own_spread
                            || in_other_spread
                            || !no_spilled_temps
                            || linear_calls.contains(&call_pc)
                            || !can_merge_borrow_call(plan, call_pc, arg_idx, source)
                            || borrow_calls
                                .iter()
                                .any(|&(c, k)| c == call_pc && k == arg_idx)
                        {
                            // Fall through to escape check if dead-after.
                        } else {
                            borrow_calls.push((call_pc, arg_idx));
                            continue;
                        }
                    }
                }
            }
            if !in_own_spread && !in_other_spread && !liveness.is_local_live_out(pc, local) {
                escape_gets.push(pc);
            } else {
                return false;
            }
        }
    }

    for obj_pc in init_obj_pcs {
        plan.tracked_object_pcs.insert(obj_pc);
    }
    for (obj_pc, rp) in self_reuse_lits {
        let last_idx = rp.field_pcs.len() - 1;
        for (i, &f_pc) in rp.field_pcs[..last_idx].iter().enumerate() {
            plan.reuse_prefix_fields.insert(f_pc, (obj_pc, i));
        }
        plan.reuse_final_fields
            .insert(rp.field_pcs[last_idx], obj_pc);
        plan.reuse_literals.insert(obj_pc, rp);
    }
    for (obj_pc, sp) in self_spread_lits {
        spread_ranges.push(obj_pc..=sp.last_pc);
        plan.reuse_spreads.insert(obj_pc, sp);
    }
    for call_pc in linear_calls {
        merge_linear_call(plan, call_pc, source);
    }
    for (call_pc, arg_idx) in borrow_calls {
        merge_borrow_call(plan, call_pc, arg_idx, source);
    }
    for d_pc in clear_drops {
        plan.clear_temp_at_drop.insert(d_pc);
    }
    for g_pc in borrow_gotos {
        plan.borrow_temp_at_goto.insert(g_pc, source);
    }
    for esc_pc in escape_gets {
        plan.escape_local_at_get.insert(esc_pc);
    }
    plan.tracked_locals.insert(local);
    true
}

/// Matches `<callee expr>; GetLocal(local); <argc-1 args>; Call(argc)` at `call_pc`.
fn find_perceus_call_arg0(
    code: &[Instruction],
    analysis: &Analysis,
    call_pc: usize,
    argc: u16,
    local: u16,
) -> Option<usize> {
    let call_depth = analysis.depth[call_pc]?;
    let arg0_depth = call_depth.checked_sub(u32::from(argc))?;
    let callee_depth = arg0_depth.checked_sub(1)?;

    for pc in (0..call_pc).rev() {
        if analysis.label[pc + 1] {
            return None;
        }
        let d = analysis.depth[pc]?;
        if d == arg0_depth {
            if matches!(
                code[pc],
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local
            ) && !range_has_materialize(code, analysis, pc + 1, call_pc)
                && pc > 0
                && analysis.depth[pc - 1].is_some_and(|prev| prev >= callee_depth)
            {
                return Some(pc);
            }
            return None;
        }
    }
    None
}

fn insn_touches_local(insn: &Instruction, local: u16) -> bool {
    matches!(
        *insn,
        Instruction::GetLocal(l)
            | Instruction::GetLocalCheck(l)
            | Instruction::PutLocal(l)
            | Instruction::InitializeLocal(l)
            | Instruction::PutLocalCheck(l)
            | Instruction::SetLocal(l)
            | Instruction::SetLocalCheck(l)
            | Instruction::SetLocalUninitialized(l)
            | Instruction::CloseLocal(l)
            | Instruction::InitializeDerivedLocal(l)
            | Instruction::ReturnDerived(l)
            if l == local
    )
}

fn insn_writes_source(insn: &Instruction, source: PerceusSource) -> bool {
    match source {
        PerceusSource::Param(p) => matches!(
            *insn,
            Instruction::PutArg(a) | Instruction::SetArg(a) if a == p
        ),
        PerceusSource::Local(local) => matches!(
            *insn,
            Instruction::PutLocal(l)
                | Instruction::InitializeLocal(l)
                | Instruction::PutLocalCheck(l)
                | Instruction::SetLocal(l)
                | Instruction::SetLocalCheck(l)
                | Instruction::SetLocalUninitialized(l)
                | Instruction::CloseLocal(l)
                | Instruction::InitializeDerivedLocal(l)
                | Instruction::ReturnDerived(l)
                if l == local
        ),
    }
}
