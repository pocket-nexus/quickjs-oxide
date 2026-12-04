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
    ClosureVariableName, ConstructorKind, EvalKind, FunctionKind, TsFieldType, TsStructSchema,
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

/// A nested spread override `k_nest: { ...cand.k_nest, ik0: ie0, ... }`
/// inside an outer [`ReuseSpreadPlan`], lowered via `TakeUniqueSlot` +
/// inner `ReuseSpreadLit` + outer `ReuseSpreadLit(REUSE_TREE_FLAG)`.
#[derive(Clone, Debug)]
pub(super) struct NestedSpreadOverride {
    /// Index into outer `ReuseSpreadPlan::field_pcs` / `keys`.
    pub(super) override_idx: usize,
    /// Constant index of the parent field name (`k_nest`).
    pub(super) parent_key: u32,
    /// Optional packed slot hint (`0..16`, or `0xff` if unknown) for `TakeUniqueSlot`.
    pub(super) parent_slot_hint: u8,
    /// Stack PC of inner `Instruction::Object`.
    pub(super) inner_obj_pc: usize,
    /// Stack PC of inner `Instruction::CopyDataProperties`.
    pub(super) inner_spread_pc: usize,
    /// Stack PCs of inner `Instruction::DefineField(ik_j)` in literal order.
    pub(super) inner_field_pcs: Vec<usize>,
    /// Constant indices of inner override keys `[ik0, ...]`.
    pub(super) inner_keys: Vec<u32>,
    /// Final stack PC of inner spread (`inner_field_pcs.last()` or `inner_spread_pc`).
    pub(super) inner_last_pc: usize,
}

/// A plain `1..=16`-field object literal lowered into `Opcode::NewPackedStruct`.
#[derive(Clone, Debug)]
pub(super) struct PackedLitPlan {
    /// Index into `UnlinkedFunction::ts_schemas()`.
    pub(super) schema_idx: u16,
    /// Stack PCs of `Instruction::DefineField(k_i)` in literal order.
    pub(super) field_pcs: Vec<usize>,
    /// Allocation ownership mode (`c` operand of `NewPackedStruct`):
    /// `0` = Safe (`rc = 255`), `1` = MaybeUnique (`rc = 1`), `2` = UniqueParent (`rc = 0x81`).
    pub(super) tracked_mode: u8,
    /// Register offset from `packed_park_base` (`temp_base + max_depth + 8 + sroa_reg_count`).
    pub(super) park_offset: u32,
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
    /// Optional nested spread override (`k_nest: { ...cand.k_nest, ... }`).
    pub(super) nested: Option<NestedSpreadOverride>,
    /// Whether outer `ReuseSpreadLit` sets `REUSE_TREE_FLAG` (linear unique children).
    pub(super) tree_mode: bool,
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
    /// Tree-Perceus unit flags (`oxide_core::bytecode::perceus_flags::*`).
    pub(super) unit_perceus_flags: u8,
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
    /// `Instruction::Object` PCs eliminated by unescaped local literal SROA.
    pub(super) sroa_object_pcs: FxHashSet<usize>,
    /// `Instruction::DefineField` PC -> scalar register for SROA field write.
    pub(super) sroa_field_writes: FxHashMap<usize, u8>,
    /// `Instruction::PutLocal` / `InitializeLocal` PCs eliminated by SROA.
    pub(super) sroa_put_pcs: FxHashSet<usize>,
    /// `Instruction::GetLocal` PC (immediately followed by `GetField`) -> scalar register.
    pub(super) sroa_field_reads: FxHashMap<usize, u8>,
    /// Total extra scalar registers reserved for SROA (placed below `Lowerer::temp_base`
    /// at `layout.temp_base .. + sroa_reg_count` so call windows never clobber them).
    pub(super) sroa_reg_count: u32,
    /// Total callee-saved parking registers reserved for `ReuseObjectLit` /
    /// `ReuseSpreadLit` (placed below `Lowerer::temp_base` at
    /// `layout.temp_base + sroa_reg_count .. + reuse_park_reg_count`).
    pub(super) reuse_park_reg_count: u32,
    /// Map from `Instruction::Object` stack PC to its `PackedLitPlan` (`NewPackedStruct`).
    pub(super) packed_literals: FxHashMap<usize, PackedLitPlan>,
    /// Lookup from non-final `DefineField` PC of a `PackedLitPlan` to `(object_pc, field_index)`.
    pub(super) packed_prefix_fields: FxHashMap<usize, (usize, usize)>,
    /// Lookup from final `DefineField` PC of a `PackedLitPlan` to `object_pc`.
    pub(super) packed_final_fields: FxHashMap<usize, usize>,
    /// Total callee-saved parking registers reserved for `NewPackedStruct`
    /// (placed below `Lowerer::temp_base` at
    /// `layout.temp_base + sroa_reg_count + reuse_park_reg_count .. + packed_park_reg_count`).
    pub(super) packed_park_reg_count: u32,
    /// Map from `ReuseLitPlan` `object_pc` to `(schema_idx, tree_mode)` for `ReusePackedStruct`.
    pub(super) reuse_packed_schemas: FxHashMap<usize, (u16, bool)>,
    /// Map from `GetField` / `GetField2` stack PC to `(slot_idx, is_primitive)` (`GetPackedSlot`).
    pub(super) packed_get_slots: FxHashMap<usize, (u8, bool)>,
    /// Map from `PutField` stack PC to `slot_idx` (`SetPackedSlot`).
    pub(super) packed_set_slots: FxHashMap<usize, u8>,
    /// `Instruction::Call` PCs whose `CallPerceus` sets `perceus_call::TREE_RETURN`.
    pub(super) tree_return_calls: FxHashSet<usize>,
    /// Borrowed sub-locals (`const sub = state.user`) cleared via `LoadUndefined` before `Return`.
    pub(super) clear_borrowed_before_return: Vec<u16>,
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

/// Zero-allocation comparison of a [`JsString`] constant against a UTF-8 `&str`.
fn js_str_eq_str(js: &JsString, s: &str) -> bool {
    if let Some(bytes) = js.flat_latin1()
        && s.is_ascii()
    {
        return bytes == s.as_bytes();
    }
    js.to_utf8_lossy() == s
}

fn const_string(function: &UnlinkedFunction, key_const: u32) -> Option<&JsString> {
    match function
        .constants()
        .get(key_const as usize)?
        .as_primitive()?
    {
        PrimitiveValue::String(s) => Some(s),
        _ => None,
    }
}

fn schema_field_slot(
    schemas: &[TsStructSchema],
    schema_idx: u16,
    function: &UnlinkedFunction,
    key_const: u32,
) -> Option<(u8, TsFieldType)> {
    let key_str = const_string(function, key_const)?;
    let schema = schemas.get(usize::from(schema_idx))?;
    for (idx, (field_name, field_ty)) in schema.fields.iter().enumerate() {
        if js_str_eq_str(key_str, field_name) {
            return Some((idx as u8, *field_ty));
        }
    }
    None
}

fn schema_has_nested(schemas: &[TsStructSchema], schema_idx: u16) -> bool {
    schemas.get(usize::from(schema_idx)).is_some_and(|s| {
        s.fields
            .iter()
            .any(|(_, ty)| matches!(ty, TsFieldType::Nested(_)))
    })
}

fn schema_matches_keys(schema: &TsStructSchema, function: &UnlinkedFunction, keys: &[u32]) -> bool {
    if schema.fields.len() != keys.len() {
        return false;
    }
    schema
        .fields
        .iter()
        .zip(keys.iter())
        .all(|((field_name, _), &k)| {
            const_string(function, k).is_some_and(|js| js_str_eq_str(js, field_name))
        })
}

/// Matches an ordered list of distinct literal string keys against
/// `function.ts_schemas()`, preferring `preferred_schema` when present and
/// falling back to a unique (or storage-identical) exact ordered field match.
fn match_ts_schema(
    function: &UnlinkedFunction,
    keys: &[u32],
    preferred_schema: Option<u16>,
) -> Option<u16> {
    let schemas = function.ts_schemas();
    if schemas.is_empty() || keys.is_empty() || keys.len() > 16 {
        return None;
    }
    if let Some(pref) = preferred_schema
        && let Some(schema) = schemas.get(usize::from(pref))
        && schema_matches_keys(schema, function, keys)
    {
        return Some(pref);
    }
    let mut found: Option<u16> = None;
    for (idx, schema) in schemas.iter().enumerate() {
        if schema_matches_keys(schema, function, keys) {
            if let Some(prev) = found {
                // Only ambiguous if the two schemas disagree on packed field storage types.
                let prev_schema = &schemas[usize::from(prev)];
                let same_storage = prev_schema
                    .fields
                    .iter()
                    .zip(schema.fields.iter())
                    .all(|((_, a), (_, b))| a.packed_field_type() == b.packed_field_type());
                if !same_storage {
                    return None;
                }
            } else {
                found = Some(idx as u16);
            }
        }
    }
    found
}

fn is_straight_line_override_insn(insn: &Instruction, source: PerceusSource) -> bool {
    !insn_writes_source(insn, source)
        && !matches!(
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
}

/// Scans `pc` (`Instruction::Object`) for `{ ...candidate, k0: e0, ..., k_{K-1}: e_{K-1} }`
/// (`0 <= K <= max_overrides`) with straight-line override expressions suitable for
/// `IsUniqueSpread` + `ReuseSpreadLit` (and straight-line `@slow` re-lowering).
/// When `allow_nested` is true, also accepts at most one nested spread override
/// `k_nest: { ...candidate.k_nest, ik0: ie0, ... }` for Tree-Perceus spine reuse.
fn scan_spread_reuse_literal(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
    max_overrides: usize,
    candidate: ReuseCandidate,
    allow_nested: bool,
    cand_schema: Option<u16>,
) -> Option<ReuseSpreadPlan> {
    let code = function.code();
    let constants = function.constants();
    let base = analysis.depth[pc]?;
    let len = code.len();
    let fusible = |at: usize| at < len && analysis.depth[at].is_some() && !analysis.label[at];
    if !fusible(pc + 1) || !fusible(pc + 2) {
        return None;
    }
    let matches_cand = |insn: &Instruction| match (candidate, insn) {
        (ReuseCandidate::Param0, Instruction::GetArg(0)) => true,
        (ReuseCandidate::Local(l), Instruction::GetLocal(x) | Instruction::GetLocalCheck(x))
            if *x == l =>
        {
            true
        }
        _ => false,
    };
    if !matches_cand(&code[pc + 1]) || !matches!(code[pc + 2], Instruction::CopyDataProperties) {
        return None;
    }

    let source = match candidate {
        ReuseCandidate::Param0 => PerceusSource::Param(0),
        ReuseCandidate::Local(l) => PerceusSource::Local(l),
    };
    let mut field_pcs = Vec::with_capacity(max_overrides);
    let mut keys = Vec::with_capacity(max_overrides);
    let mut nested: Option<NestedSpreadOverride> = None;

    let mut next = pc + 3;
    while next < len {
        let insn = &code[next];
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
            next += 1;
            continue;
        }
        // Check for a nested spread override `k_nest: { ...cand.k_nest, ik0: ie0, ... }`
        // starting right at depth `base + 1` (value slot of the outer `DefineField(k_nest)`).
        if allow_nested
            && nested.is_none()
            && depth == base + 1
            && matches!(insn, Instruction::Object)
            && fusible(next + 1)
            && fusible(next + 2)
            && fusible(next + 3)
            && matches_cand(&code[next + 1])
            && let Instruction::GetField(parent_key) = code[next + 2]
            && matches!(code[next + 3], Instruction::CopyDataProperties)
        {
            let inner_obj_pc = next;
            let inner_spread_pc = next + 3;
            let mut inner_field_pcs = Vec::new();
            let mut inner_keys = Vec::new();
            let mut inner_pc = inner_spread_pc + 1;
            while inner_pc < len {
                let id = analysis.depth[inner_pc]?;
                if id <= base + 1 {
                    break;
                }
                if analysis.label[inner_pc] {
                    return None;
                }
                let inner_insn = &code[inner_pc];
                if id == base + 3
                    && let Instruction::DefineField(ik) = *inner_insn
                {
                    let Some(PrimitiveValue::String(s)) =
                        constants.get(ik as usize)?.as_primitive()
                    else {
                        return None;
                    };
                    if super::is_tagged_int_atom(s) {
                        return None;
                    }
                    inner_field_pcs.push(inner_pc);
                    inner_keys.push(ik);
                    inner_pc += 1;
                    continue;
                }
                let (popped, _) = inner_insn.stack_effect();
                if popped as u32 >= id - (base + 1) {
                    if matches!(
                        inner_insn,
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
                if !is_straight_line_override_insn(inner_insn, source) {
                    return None;
                }
                inner_pc += 1;
            }
            // Must be immediately followed by outer `DefineField(k)` matching `parent_key`'s string at depth `base + 2`!
            let outer_key = match code.get(inner_pc) {
                Some(Instruction::DefineField(k))
                    if fusible(inner_pc)
                        && analysis.depth[inner_pc] == Some(base + 2)
                        && const_string(function, *k)
                            .zip(const_string(function, parent_key))
                            .is_some_and(|(a, b)| a == b) =>
                {
                    *k
                }
                _ => return None,
            };
            let Some(PrimitiveValue::String(ps)) =
                constants.get(outer_key as usize)?.as_primitive()
            else {
                return None;
            };
            if super::is_tagged_int_atom(ps) {
                return None;
            }
            let parent_slot_hint = cand_schema
                .and_then(|sid| schema_field_slot(function.ts_schemas(), sid, function, outer_key))
                .map_or(0xffu8, |(slot, _)| slot);
            let inner_last_pc = inner_field_pcs.last().copied().unwrap_or(inner_spread_pc);
            let override_idx = keys.len();
            field_pcs.push(inner_pc);
            keys.push(outer_key);
            nested = Some(NestedSpreadOverride {
                override_idx,
                parent_key: outer_key,
                parent_slot_hint,
                inner_obj_pc,
                inner_spread_pc,
                inner_field_pcs,
                inner_keys,
                inner_last_pc,
            });
            next = inner_pc + 1;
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
        if !is_straight_line_override_insn(insn, source) {
            return None;
        }
        next += 1;
    }

    if let Some(ref nest) = nested {
        // Parking registers needed: `keys.len() + inner_keys.len().max(1) + 1 <= max_overrides`.
        let needed = keys.len() + nest.inner_keys.len().max(1) + 1;
        if needed > max_overrides {
            return None;
        }
    }

    let last_pc = field_pcs.last().copied().unwrap_or(pc + 2);
    let tree_mode = nested.is_some();
    Some(ReuseSpreadPlan {
        spread_pc: pc + 2,
        field_pcs,
        keys,
        last_pc,
        candidate,
        nested,
        tree_mode,
    })
}

/// Scans a plain literal starting at `pc` (`Instruction::Object`), returning
/// its `(field_define_pc, key_const)` pairs (`1..=16` distinct string keys).
///
/// Field initializer expressions may contain local forward control flow
/// (`?:`, `||`, `&&`, `??`) as long as every jump stays within its field's
/// slice `val_start..=def_pc`, no external jump enters the literal, the catch
/// region stays unchanged, and nothing inside a field expression pops the
/// object slot at `base`.
fn scan_plain_literal_fields(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    pc: usize,
) -> Option<Vec<(usize, u32)>> {
    let base = analysis.depth[pc]?;
    let region = analysis.regions[pc];
    let code = function.code();
    let constants = function.constants();
    let mut fields = Vec::new();
    let mut val_start = pc + 1;
    let mut max_jump_target = 0usize;
    let mut saw_internal_label = false;

    for (next, insn) in code.iter().enumerate().skip(pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            if max_jump_target > next {
                return None;
            }
            break;
        }
        if analysis.regions[next] != region {
            return None;
        }
        if next == val_start {
            if depth != base + 1 || analysis.label[next] {
                return None;
            }
            if !fields.is_empty() && matches!(insn, Instruction::Goto(_)) {
                break;
            }
        } else if analysis.label[next] {
            saw_internal_label = true;
        }

        if depth == base + 2
            && max_jump_target <= next
            && let Instruction::DefineField(name) = *insn
        {
            fields.push((next, name));
            if fields.len() > 16 {
                return None;
            }
            val_start = next + 1;
            max_jump_target = 0;
            continue;
        }

        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            if next != val_start || max_jump_target != 0 {
                return None;
            }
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

        match *insn {
            Instruction::Goto(t) | Instruction::IfTrue(t) | Instruction::IfFalse(t) => {
                let target = t as usize;
                if target <= next {
                    return None;
                }
                max_jump_target = max_jump_target.max(target);
            }
            Instruction::Catch(_)
            | Instruction::DropCatch
            | Instruction::NipCatch
            | Instruction::Gosub(_)
            | Instruction::Ret
            | Instruction::Return
            | Instruction::ReturnDerived(_)
            | Instruction::Throw
            | Instruction::ThrowReadOnly(_)
            | Instruction::ThrowRedeclaration(_)
            | Instruction::ThrowDeleteSuper
            | Instruction::ThrowIteratorMissingThrow
            | Instruction::ForInStart
            | Instruction::ForOfStart
            | Instruction::ForAwaitOfStart
            | Instruction::InitialYield
            | Instruction::Yield
            | Instruction::YieldStar
            | Instruction::AsyncYieldStar
            | Instruction::Await => {
                return None;
            }
            _ => {}
        }
    }
    if max_jump_target != 0 || fields.is_empty() {
        return None;
    }
    let last_define_pc = fields.last().unwrap().0;
    if saw_internal_label {
        let lit_range = (pc + 1)..=last_define_pc;
        for (src_pc, insn) in code.iter().enumerate() {
            if analysis.depth[src_pc].is_none() || (src_pc > pc && src_pc < last_define_pc) {
                continue;
            }
            let ext_target = match *insn {
                Instruction::Goto(t)
                | Instruction::IfTrue(t)
                | Instruction::IfFalse(t)
                | Instruction::Catch(t)
                | Instruction::Gosub(t) => Some(t as usize),
                _ => None,
            };
            if ext_target.is_some_and(|t| lit_range.contains(&t)) {
                return None;
            }
            if matches!(*insn, Instruction::Gosub(_)) && lit_range.contains(&(src_pc + 1)) {
                return None;
            }
        }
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

    // Bail out on eval, generator/async, derived constructor, spilled-temp units,
    // `arguments`/`rest`, or oversized functions whose exact liveness table overflowed.
    if (liveness.is_empty()
        && (function.ts_schemas().is_empty()
            || metadata.local_count > 0
            || metadata.argument_count > 0))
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
    let ts_schemas = function.ts_schemas();
    let param_schemas: [Option<u16>; 8] = if ts_schemas.is_empty() {
        [None; 8]
    } else {
        std::array::from_fn(|i| metadata.ts_param_hints[i].as_struct())
    };
    let local_defs = function.local_definitions();
    let local_count = usize::from(metadata.local_count);
    let mut local_schemas: Vec<Option<u16>> = if ts_schemas.is_empty() {
        Vec::new()
    } else {
        (0..local_count)
            .map(|l| local_defs.get(l).and_then(|d| d.ts_hint.as_struct()))
            .collect()
    };

    // Track stack PC ranges belonging to planned spread literals so nested
    // Perceus plans don't attach double-lowered metadata inside `@slow` regions.
    let mut spread_ranges: Vec<std::ops::RangeInclusive<usize>> = Vec::new();
    let mut tree_locals: FxHashSet<u16> = FxHashSet::default();
    let mut state_init_obj_local: FxHashMap<usize, u16> = FxHashMap::default();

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
            param_schemas[0],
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

    // ---- 1d. Unescaped local plain-literal SROA (0B heap allocation) ----
    let mut sroa_claimed_locals: FxHashSet<u16> = FxHashSet::default();
    if !is_script_or_module && no_spilled_temps && metadata.eval_kind == EvalKind::None {
        // Place SROA registers strictly below `Lowerer::temp_base` so no
        // overlapping call window (`>= Lowerer::temp_base`) can clobber them.
        let sroa_base = temp_base;
        let mut next_sroa_reg = sroa_base;
        let mut used_sroa_pcs: FxHashSet<usize> = FxHashSet::default();
        for (obj_pc, insn) in code.iter().enumerate() {
            if !matches!(insn, Instruction::Object)
                || analysis.depth[obj_pc] != Some(0)
                || plan.reuse_literals.contains_key(&obj_pc)
                || plan.reuse_spreads.contains_key(&obj_pc)
                || in_spread(obj_pc, &spread_ranges)
            {
                continue;
            }
            let Some(fields) = scan_plain_literal_fields(function, analysis, obj_pc) else {
                continue;
            };
            if fields.len() > MAX_REUSE_FIELDS {
                continue;
            }
            let last_define_pc = fields.last().unwrap().0;
            // Skip nested object literals so Perceus `owned_child_init_pcs` reclaims
            // both parent and child instead of leaving nested children untracked.
            if ((obj_pc + 1)..=last_define_pc).any(|p| matches!(code[p], Instruction::Object)) {
                continue;
            }
            let put_pc = last_define_pc + 1;
            if put_pc >= code.len() || analysis.depth[put_pc].is_none() || analysis.label[put_pc] {
                continue;
            }
            let (local, is_lexical_init) = match code[put_pc] {
                Instruction::InitializeLocal(l) => (l, true),
                Instruction::PutLocal(l) => (l, false),
                _ => continue,
            };
            let local_idx = usize::from(local);
            if local_idx >= local_count
                || captured_locals[local_idx]
                || local_writes[local_idx] != 1
                || sroa_claimed_locals.contains(&local)
            {
                continue;
            }
            if next_sroa_reg
                + fields.len() as u32
                + analysis.max_depth
                + (MAX_REUSE_FIELDS as u32 * 2)
                + 2
                >= oxide_core::bytecode::WINDOW
            {
                break;
            }
            // Reject if any field initializer reads `local`, or if `local` has any
            // read that is not an immediately-fused `GetField(known_key)` after
            // `put_pc`. For `var` (`PutLocal`), also require straight-line dominance
            // (no labels between `put_pc` and the read) so uninitialized `var` reads
            // still throw `TypeError`.
            let mut ok = true;
            let mut reads: Vec<(usize, usize)> = Vec::new();
            for (pc, insn) in code.iter().enumerate() {
                if analysis.depth[pc].is_none() {
                    continue;
                }
                match *insn {
                    Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local => {
                        let is_check = matches!(*insn, Instruction::GetLocalCheck(_));
                        let has_label_between =
                            pc > put_pc && ((put_pc + 1)..=pc).any(|p| analysis.label[p]);
                        if pc <= put_pc
                            || pc + 1 >= code.len()
                            || analysis.depth[pc + 1].is_none()
                            || analysis.label[pc + 1]
                            || used_sroa_pcs.contains(&pc)
                            || ((!is_lexical_init || is_check) && has_label_between)
                        {
                            ok = false;
                            break;
                        }
                        if let Instruction::GetField(key_const) = code[pc + 1]
                            && let Some(field_idx) = fields.iter().position(|&(_, k)| {
                                k == key_const
                                    || const_string(function, k)
                                        .zip(const_string(function, key_const))
                                        .is_some_and(|(a, b)| a == b)
                            })
                        {
                            reads.push((pc, field_idx));
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if !ok || reads.is_empty() {
                continue;
            }
            // Also ensure no nested object inside `obj_pc..=last_define_pc` was claimed for SROA.
            if (obj_pc..=last_define_pc).any(|p| plan.sroa_object_pcs.contains(&p)) {
                continue;
            }
            let base_reg = next_sroa_reg as u8;
            next_sroa_reg += fields.len() as u32;
            plan.sroa_object_pcs.insert(obj_pc);
            plan.sroa_put_pcs.insert(put_pc);
            for (field_idx, &(def_pc, _)) in fields.iter().enumerate() {
                plan.sroa_field_writes
                    .insert(def_pc, base_reg + field_idx as u8);
            }
            for (get_pc, field_idx) in reads {
                plan.sroa_field_reads
                    .insert(get_pc, base_reg + field_idx as u8);
                used_sroa_pcs.insert(get_pc);
            }
            sroa_claimed_locals.insert(local);
        }
        plan.sroa_reg_count = next_sroa_reg - sroa_base;
    }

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
                    && !plan.reuse_spreads.contains_key(&pc)
                    && !plan.sroa_object_pcs.contains(&pc) =>
            {
                if let Some(fields) = scan_plain_literal_fields(function, analysis, pc)
                    && let Some(&(last_pc, _)) = fields.last()
                    && fusible(last_pc + 1)
                {
                    let next_pc = last_pc + 1;
                    if matches!(code[next_pc], Instruction::DefineField(_)) {
                        child_obj_for_field.insert(next_pc, pc);
                    } else if let Some(l) = consuming_target(next_pc) {
                        if !ts_schemas.is_empty()
                            && local_schemas
                                .get(usize::from(l))
                                .copied()
                                .flatten()
                                .is_none()
                        {
                            let keys: Vec<u32> = fields.iter().map(|&(_, k)| k).collect();
                            if let Some(sid) = match_ts_schema(function, &keys, None) {
                                local_schemas[usize::from(l)] = Some(sid);
                            }
                        }
                        obj_for_put.insert(next_pc, pc);
                        add_cand(l);
                    }
                } else if max_spread > 0
                    && fusible(pc + 1)
                    && fusible(pc + 2)
                    && matches!(code[pc + 2], Instruction::CopyDataProperties)
                    && let Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) = code[pc + 1]
                    && let Some(sp) = {
                        let cand_schema = local_schemas.get(usize::from(l)).copied().flatten();
                        let allow_nested =
                            cand_schema.is_some_and(|sid| schema_has_nested(ts_schemas, sid));
                        scan_spread_reuse_literal(
                            function,
                            analysis,
                            pc,
                            max_spread,
                            ReuseCandidate::Local(l),
                            allow_nested,
                            cand_schema,
                        )
                    }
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

    if !candidate_locals.is_empty() {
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
            // Never track a local that is live across or inside any enclosing `catch`
            // or iterator region (`validate.rs` propagates register states along
            // covering handler edges even when `local` is dead in the `catch` body).
            let any_catch_live = (0..code.len()).any(|pc| {
                analysis.depth[pc].is_some()
                    && (liveness.is_local_catch_live(pc, local)
                        || (analysis.regions[pc] != super::analysis::NO_REGION
                            && (liveness.is_local_live_out(pc, local)
                                || insn_touches_local(&code[pc], local))))
            });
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
            let local_schema = local_schemas.get(local_idx).copied().flatten();
            if try_plan_state_reuse_local(
                function,
                analysis,
                liveness,
                local,
                no_spilled_temps,
                max_reuse,
                max_spread,
                local_schema,
                &obj_for_put,
                &spread_obj_for_put,
                &mut spread_ranges,
                &mut tree_locals,
                &mut state_init_obj_local,
                &mut plan,
            ) {
                tracked_phys_slots.insert(phys_slot);
            }
        }
    }

    // Compute callee-saved parking register budget for `reuse_literals` / `reuse_spreads`
    // (placed below `Lowerer::temp_base` so calls inside override expressions cannot clobber them).
    let mut reuse_park = 0u32;
    for rp in plan.reuse_literals.values() {
        if rp.keys.len() > 2 {
            reuse_park = reuse_park.max(rp.keys.len() as u32);
        }
    }
    for sp in plan.reuse_spreads.values() {
        if let Some(ref nest) = sp.nested {
            let needed = (sp.keys.len() + nest.inner_keys.len().max(1) + 1) as u32;
            reuse_park = reuse_park.max(needed);
        } else if sp.keys.len() > 1 {
            reuse_park = reuse_park.max(sp.keys.len() as u32);
        }
    }
    plan.reuse_park_reg_count = reuse_park;

    // ---- 3. TypeScript Schema-Aware PackedStruct, Zero-IC Slot Access & Tree Perceus ----
    if !ts_schemas.is_empty() {
        plan_ts_packed_and_slots(
            function,
            analysis,
            liveness,
            captured_locals,
            window_locals,
            temp_base,
            no_spilled_temps,
            coalesced_slot_of,
            &local_writes,
            &param_schemas,
            &mut local_schemas,
            &spread_ranges,
            &tree_locals,
            &state_init_obj_local,
            &mut plan,
        );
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

/// Checks whether a `GetField` read at `use_pc` on a `UniqueParent` / `TREE_BORROW`
/// receiver of schema `sid` is statically primitive (`is_prim = true`) or a
/// chained `nested -> prim` read (`GetField(nested); GetField(prim)`), so
/// `validate.rs` sees `STATE_SAFE` with zero lingering `STATE_BORROWED_LOCAL`.
fn is_tree_safe_get_field(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    sid: u16,
    use_pc: usize,
) -> bool {
    let code = function.code();
    let schemas = function.ts_schemas();
    let Instruction::GetField(k1) = code[use_pc] else {
        return false;
    };
    let Some((_, ty1)) = schema_field_slot(schemas, sid, function, k1) else {
        return false;
    };
    if ty1.is_primitive() {
        return true;
    }
    if let TsFieldType::Nested(child_sid) = ty1
        && use_pc + 1 < code.len()
        && analysis.depth[use_pc + 1].is_some()
        && !analysis.label[use_pc + 1]
        && let Instruction::GetField(k2) = code[use_pc + 1]
        && let Some((_, ty2)) = schema_field_slot(schemas, child_sid, function, k2)
        && ty2.is_primitive()
    {
        return true;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn try_plan_perceus_unique_param0(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    no_spilled_temps: bool,
    max_reuse: usize,
    max_spread: usize,
    param0_schema: Option<u16>,
    spread_ranges: &mut Vec<std::ops::RangeInclusive<usize>>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];
    let ts_schemas = function.ts_schemas();
    let allow_nested = param0_schema.is_some_and(|sid| schema_has_nested(ts_schemas, sid));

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
    let mut has_nested_spread = false;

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
                    allow_nested,
                    param0_schema,
                )
                && fusible(sp.last_pc + 1)
                && matches!(code[sp.last_pc + 1], Instruction::Return)
                && !liveness.is_arg_live_out(sp.last_pc, 0)
            {
                spread_get_pcs.insert(pc + 1);
                if let Some(ref nest) = sp.nested {
                    spread_get_pcs.insert(nest.inner_obj_pc + 1);
                    has_nested_spread = true;
                }
                lit_ranges.push(pc..=sp.last_pc);
                reuse_spreads.push((pc, sp));
            }
        }
    }

    if reuse_lits.is_empty() && reuse_spreads.is_empty() {
        return false;
    }

    // Verify every `GetArg(0)` is either:
    //  - consumed by a planned `ReuseSpreadPlan` (`...s` or `...s.k_nest`),
    //  - returned directly (`return s;`),
    //  - a non-escaping read / destructure / borrowed call argument, or
    //  - outside any reuse literal and dead-after (`!live_out`) -> `EscapeReg r1`.
    let mut saw_object_read = !reuse_spreads.is_empty();
    let mut escape_gets = FxHashSet::default();
    let mut clear_drops = Vec::new();
    let mut borrow_gotos = Vec::new();
    let mut borrow_calls = Vec::new();
    let mut tree_reads_ok = has_nested_spread && reuse_lits.is_empty();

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
                            if tree_reads_ok {
                                let ok = param0_schema.is_some_and(|sid| {
                                    is_tree_safe_get_field(function, analysis, sid, use_pc)
                                });
                                if !ok {
                                    tree_reads_ok = false;
                                }
                            }
                        }
                        continue;
                    }
                    NonEscapeUse::Destructure { goto_pc, drop_pc } => {
                        if in_reuse_lit || (goto_pc.is_some() && !no_spilled_temps) {
                            return false;
                        }
                        tree_reads_ok = false;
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

    if has_nested_spread && !tree_reads_ok {
        return false;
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
    if has_nested_spread {
        plan.unit_perceus_flags |= oxide_core::bytecode::perceus_flags::TREE_PARAM0;
    }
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
    for (obj_pc, mut sp) in reuse_spreads {
        if has_nested_spread {
            sp.tree_mode = true;
        }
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
            if analysis.regions[obj_pc] == super::analysis::NO_REGION
                && let Some(fields) = scan_plain_literal_fields(function, analysis, obj_pc)
            {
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
    local_schema: Option<u16>,
    obj_for_put: &FxHashMap<usize, usize>,
    spread_obj_for_put: &FxHashMap<usize, usize>,
    spread_ranges: &mut Vec<std::ops::RangeInclusive<usize>>,
    tree_locals: &mut FxHashSet<u16>,
    state_init_obj_local: &mut FxHashMap<usize, u16>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];
    let ts_schemas = function.ts_schemas();
    let has_nested_schema = local_schema.is_some_and(|sid| schema_has_nested(ts_schemas, sid));

    let mut init_obj_pcs = Vec::new();
    let mut self_reuse_lits = Vec::new();
    let mut self_spread_lits = Vec::new();
    let mut linear_calls = Vec::new();
    let mut consumed_get_pcs = FxHashSet::default();
    let mut has_nested_spread = false;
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
                    has_nested_schema,
                    local_schema,
                )
                && sp.last_pc == pc - 1
                && !(cand_obj..=pc).any(|k| liveness.is_local_catch_live(k, local))
            {
                consumed_get_pcs.insert(cand_obj + 1);
                if let Some(ref nest) = sp.nested {
                    consumed_get_pcs.insert(nest.inner_obj_pc + 1);
                    has_nested_spread = true;
                }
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
    let mut tree_reads_ok = has_nested_schema && self_reuse_lits.is_empty();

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
                    NonEscapeUse::Read { use_pc, .. } => {
                        if tree_reads_ok
                            && matches!(
                                code[use_pc],
                                Instruction::GetField(_) | Instruction::GetArrayEl
                            )
                            && !local_schema.is_some_and(|sid| {
                                is_tree_safe_get_field(function, analysis, sid, use_pc)
                            })
                        {
                            tree_reads_ok = false;
                        }
                        continue;
                    }
                    NonEscapeUse::Destructure { goto_pc, drop_pc } => {
                        if in_own_spread
                            || in_other_spread
                            || (goto_pc.is_some() && !no_spilled_temps)
                        {
                            return false;
                        }
                        tree_reads_ok = false;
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

    if has_nested_spread && !tree_reads_ok {
        return false;
    }

    let is_tree_local =
        tree_reads_ok && (has_nested_spread || (!linear_calls.is_empty() && has_nested_schema));

    for obj_pc in init_obj_pcs {
        plan.tracked_object_pcs.insert(obj_pc);
        state_init_obj_local.insert(obj_pc, local);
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
    for (obj_pc, mut sp) in self_spread_lits {
        if is_tree_local {
            sp.tree_mode = true;
        }
        spread_ranges.push(obj_pc..=sp.last_pc);
        plan.reuse_spreads.insert(obj_pc, sp);
    }
    for call_pc in linear_calls {
        merge_linear_call(plan, call_pc, source);
        if is_tree_local {
            plan.tree_return_calls.insert(call_pc);
        }
    }
    if is_tree_local {
        tree_locals.insert(local);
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

/// TypeScript schema-aware planner:
/// 1. Matches plain `1..=16`-field object literals against `function.ts_schemas()`
///    for compact `0xFFFF` `NewPackedStruct` allocation (supporting nested packed
///    literals via non-overlapping scratch parking offsets and `c = 2` Tree-RC).
/// 2. Promotes matching `ReuseLitPlan`s to `ReusePackedStruct`.
/// 3. Recognizes nested borrowed sub-locals (`const sub = state.user; return sub.x + sub.y;`)
///    and sets `perceus_flags::TREE_BORROW` when all borrowed-param reads are tree-safe.
/// 4. Propagates `Option<u16>` schemas across params, locals, and intra-block stack
///    values to lower `GetField`/`GetField2`/`PutField` to zero-IC `GetPackedSlot`/`SetPackedSlot`.
#[allow(clippy::too_many_arguments)]
fn plan_ts_packed_and_slots(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_locals: &[bool],
    window_locals: u32,
    temp_base: u32,
    no_spilled_temps: bool,
    coalesced_slot_of: &[u16],
    local_writes: &[u32],
    param_schemas: &[Option<u16>; 8],
    local_schemas: &mut [Option<u16>],
    spread_ranges: &[std::ops::RangeInclusive<usize>],
    tree_locals: &FxHashSet<u16>,
    state_init_obj_local: &FxHashMap<usize, u16>,
    plan: &mut PerceusPlan,
) {
    let code = function.code();
    let len = code.len();
    let ts_schemas = function.ts_schemas();
    let metadata = function.metadata();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];
    let in_spread = |pc: usize| spread_ranges.iter().any(|r| r.contains(&pc));

    // ---- A. Match plain `1..=16`-field literals -> `NewPackedStruct` ----
    let packed_park_base = temp_base + plan.sroa_reg_count + plan.reuse_park_reg_count;
    // Active enclosing packed literals: `(last_define_pc, park_end, schema_idx, tracked_mode)`.
    let mut active_packed: Vec<(usize, u32, u16, u8)> = Vec::new();
    let mut max_park_used = 0u32;

    if no_spilled_temps {
        for (obj_pc, insn) in code.iter().enumerate() {
            while let Some(&(last_pc, _, _, _)) = active_packed.last() {
                if last_pc < obj_pc {
                    active_packed.pop();
                } else {
                    break;
                }
            }
            if !matches!(insn, Instruction::Object)
                || analysis.depth[obj_pc].is_none()
                || plan.sroa_object_pcs.contains(&obj_pc)
                || plan.reuse_literals.contains_key(&obj_pc)
                || plan.reuse_spreads.contains_key(&obj_pc)
                || in_spread(obj_pc)
            {
                continue;
            }
            let Some(fields) = scan_plain_literal_fields(function, analysis, obj_pc) else {
                continue;
            };
            let count = fields.len();
            if count == 0 || count > 16 {
                continue;
            }
            let last_define_pc = fields[count - 1].0;
            let next_pc = last_define_pc + 1;

            let mut preferred_schema = None;
            let mut target_local: Option<u16> = None;
            let mut parent_is_tree_packed = false;
            if fusible(next_pc) {
                match code[next_pc] {
                    Instruction::InitializeLocal(l)
                    | Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l) => {
                        target_local = Some(l);
                        preferred_schema = local_schemas.get(usize::from(l)).copied().flatten();
                    }
                    Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)
                        if fusible(next_pc + 1)
                            && matches!(code[next_pc + 1], Instruction::Drop) =>
                    {
                        target_local = Some(l);
                        preferred_schema = local_schemas.get(usize::from(l)).copied().flatten();
                    }
                    Instruction::Return => {
                        preferred_schema = metadata.ts_return_hint.as_struct();
                    }
                    Instruction::DefineField(parent_key) => {
                        if let Some(&(_, _, parent_sid, parent_mode)) = active_packed.last() {
                            if let Some((_, TsFieldType::Nested(child_sid))) =
                                schema_field_slot(ts_schemas, parent_sid, function, parent_key)
                            {
                                preferred_schema = Some(child_sid);
                            }
                            if parent_mode == 2 {
                                parent_is_tree_packed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }

            let keys: Vec<u32> = fields.iter().map(|&(_, k)| k).collect();
            let Some(schema_idx) = match_ts_schema(function, &keys, preferred_schema) else {
                continue;
            };

            let park_offset = active_packed.last().map_or(0, |&(_, end, _, _)| end);
            let park_end = park_offset + count as u32;
            if packed_park_base + park_end + analysis.max_depth >= oxide_core::bytecode::WINDOW {
                continue;
            }

            let tracked_mode = if plan.tracked_object_pcs.contains(&obj_pc) {
                let is_tree_state_init = state_init_obj_local
                    .get(&obj_pc)
                    .is_some_and(|l| tree_locals.contains(l));
                let has_owned_child = fields
                    .iter()
                    .any(|&(f_pc, _)| plan.owned_child_init_pcs.contains(&f_pc));
                if (is_tree_state_init || has_owned_child)
                    && analysis.regions[obj_pc] == super::analysis::NO_REGION
                {
                    2u8
                } else {
                    1u8
                }
            } else if parent_is_tree_packed {
                1u8
            } else {
                0u8
            };

            let field_pcs: Vec<usize> = fields.iter().map(|&(f_pc, _)| f_pc).collect();
            let last_idx = field_pcs.len() - 1;
            for (i, &f_pc) in field_pcs[..last_idx].iter().enumerate() {
                plan.packed_prefix_fields.insert(f_pc, (obj_pc, i));
            }
            plan.packed_final_fields.insert(field_pcs[last_idx], obj_pc);
            plan.packed_literals.insert(
                obj_pc,
                PackedLitPlan {
                    schema_idx,
                    field_pcs,
                    tracked_mode,
                    park_offset,
                },
            );
            max_park_used = max_park_used.max(park_end);
            active_packed.push((last_define_pc, park_end, schema_idx, tracked_mode));

            if let Some(l) = target_local
                && local_writes.get(usize::from(l)).copied() == Some(1)
                && local_schemas
                    .get(usize::from(l))
                    .copied()
                    .flatten()
                    .is_none()
            {
                local_schemas[usize::from(l)] = Some(schema_idx);
            }
        }
    }
    plan.packed_park_reg_count = max_park_used;

    // ---- B. Promote matching `ReuseLitPlan`s -> `ReusePackedStruct` ----
    for (&obj_pc, rp) in &plan.reuse_literals {
        let preferred = match rp.candidate {
            ReuseCandidate::Param0 => metadata.ts_return_hint.as_struct().or(param_schemas[0]),
            ReuseCandidate::Local(l) => local_schemas.get(usize::from(l)).copied().flatten(),
        };
        if let Some(schema_idx) = match_ts_schema(function, &rp.keys, preferred) {
            let tree_mode = match rp.candidate {
                ReuseCandidate::Param0 => {
                    (plan.unit_perceus_flags & oxide_core::bytecode::perceus_flags::TREE_PARAM0)
                        != 0
                }
                ReuseCandidate::Local(l) => tree_locals.contains(&l),
            };
            plan.reuse_packed_schemas
                .insert(obj_pc, (schema_idx, tree_mode));
        }
    }

    // ---- C. Infer nested borrowed sub-locals & `TREE_BORROW` ----
    // First infer `local_schemas[sub]` for single-write `const sub = param.nested;`.
    let mut borrowed_sub_locals: FxHashMap<usize, (u16, u16)> = FxHashMap::default();
    for pc in 0..len {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if let Instruction::GetArg(a) = code[pc]
            && let Some(sid) = param_schemas.get(usize::from(a)).copied().flatten()
            && fusible(pc + 1)
            && fusible(pc + 2)
            && let Instruction::GetField(k) = code[pc + 1]
            && let Some((_, TsFieldType::Nested(child_sid))) =
                schema_field_slot(ts_schemas, sid, function, k)
            && let Instruction::InitializeLocal(sub) | Instruction::PutLocal(sub) = code[pc + 2]
        {
            let sub_idx = usize::from(sub);
            if local_writes.get(sub_idx).copied() == Some(1) {
                if local_schemas.get(sub_idx).copied().flatten().is_none() {
                    local_schemas[sub_idx] = Some(child_sid);
                }
                borrowed_sub_locals.insert(pc + 1, (sub, child_sid));
            }
        }
    }

    if plan.unit_borrow_args != 0 {
        let mut all_borrowed_tree_safe = true;
        let mut saw_nested_param = false;
        let mut clear_subs: Vec<u16> = Vec::new();

        for (arg_idx, &param_schema) in param_schemas.iter().enumerate().take(8usize) {
            if (plan.unit_borrow_args & (1u8 << arg_idx)) == 0 {
                continue;
            }
            let Some(sid) = param_schema else {
                all_borrowed_tree_safe = false;
                break;
            };
            if schema_has_nested(ts_schemas, sid) {
                saw_nested_param = true;
            }
            let arg_u16 = arg_idx as u16;
            for pc in 0..len {
                if analysis.depth[pc].is_none() {
                    continue;
                }
                if !matches!(code[pc], Instruction::GetArg(a) if a == arg_u16) {
                    continue;
                }
                let Some(use_kind) = classify_non_escaping_use(
                    code,
                    analysis,
                    pc,
                    PerceusSource::Param(arg_u16),
                    false,
                    true,
                ) else {
                    all_borrowed_tree_safe = false;
                    break;
                };
                match use_kind {
                    NonEscapeUse::Read { use_pc, .. } => {
                        if matches!(code[use_pc], Instruction::GetArrayEl) {
                            all_borrowed_tree_safe = false;
                            break;
                        }
                        if matches!(code[use_pc], Instruction::GetField(_)) {
                            if is_tree_safe_get_field(function, analysis, sid, use_pc) {
                                continue;
                            }
                            // Allow `const sub = param.nested; return sub.x + sub.y;` when
                            // `sub` is uncaptured, non-wide, non-catch-live, and only read
                            // via primitive `GetField`s after its initialization.
                            if let Some(&(sub, child_sid)) = borrowed_sub_locals.get(&use_pc) {
                                let sub_idx = usize::from(sub);
                                let put_pc = use_pc + 1;
                                let phys_ok = coalesced_slot_of
                                    .get(sub_idx)
                                    .is_some_and(|&s| u32::from(s) < window_locals);
                                let sub_ok = !captured_locals.get(sub_idx).copied().unwrap_or(true)
                                    && phys_ok
                                    && !plan.tracked_locals.contains(&sub)
                                    && !(0..len).any(|k| {
                                        analysis.depth[k].is_some()
                                            && liveness.is_local_catch_live(k, sub)
                                    })
                                    && (0..len).all(|k| {
                                        if analysis.depth[k].is_none() {
                                            return true;
                                        }
                                        match code[k] {
                                            Instruction::GetLocal(l)
                                            | Instruction::GetLocalCheck(l)
                                                if l == sub =>
                                            {
                                                k > put_pc
                                                    && fusible(k + 1)
                                                    && is_tree_safe_get_field(
                                                        function,
                                                        analysis,
                                                        child_sid,
                                                        k + 1,
                                                    )
                                            }
                                            _ => true,
                                        }
                                    });
                                if sub_ok {
                                    saw_nested_param = true;
                                    if !clear_subs.contains(&sub) {
                                        clear_subs.push(sub);
                                    }
                                    continue;
                                }
                            }
                            all_borrowed_tree_safe = false;
                            break;
                        }
                    }
                    NonEscapeUse::Destructure { .. } => {
                        all_borrowed_tree_safe = false;
                        break;
                    }
                    NonEscapeUse::BorrowCall { .. } => {}
                }
            }
            if !all_borrowed_tree_safe {
                break;
            }
        }

        if all_borrowed_tree_safe && saw_nested_param {
            plan.unit_perceus_flags |= oxide_core::bytecode::perceus_flags::TREE_BORROW;
            plan.clear_borrowed_before_return = clear_subs;
        }
    }

    // ---- D. Forward symbolic schema propagation -> `GetPackedSlot` & `SetPackedSlot` ----
    let mut schema_stack: Vec<Option<u16>> = Vec::with_capacity(analysis.max_depth as usize + 4);
    for (pc, insn) in code.iter().enumerate() {
        let Some(depth) = analysis.depth[pc] else {
            schema_stack.clear();
            continue;
        };
        let depth = depth as usize;
        if analysis.label[pc] {
            schema_stack.clear();
            schema_stack.resize(depth, None);
        } else {
            schema_stack.resize(depth, None);
        }

        match *insn {
            Instruction::GetArg(a) => {
                schema_stack.push(param_schemas.get(usize::from(a)).copied().flatten());
            }
            Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                schema_stack.push(local_schemas.get(usize::from(l)).copied().flatten());
            }
            Instruction::Dup => {
                let top = schema_stack.last().copied().flatten();
                schema_stack.push(top);
            }
            Instruction::ToObject => {}
            Instruction::Object => {
                schema_stack.push(plan.packed_literals.get(&pc).map(|p| p.schema_idx));
            }
            Instruction::GetField(key_const) => {
                let recv = schema_stack.pop().flatten();
                let next_schema = if let Some(sid) = recv
                    && let Some((slot, ty)) =
                        schema_field_slot(ts_schemas, sid, function, key_const)
                {
                    plan.packed_get_slots.insert(pc, (slot, ty.is_primitive()));
                    match ty {
                        TsFieldType::Nested(child) => Some(child),
                        _ => None,
                    }
                } else {
                    None
                };
                schema_stack.push(next_schema);
            }
            Instruction::GetField2(key_const) => {
                let recv = schema_stack.last().copied().flatten();
                let next_schema = if let Some(sid) = recv
                    && let Some((slot, ty)) =
                        schema_field_slot(ts_schemas, sid, function, key_const)
                {
                    plan.packed_get_slots.insert(pc, (slot, ty.is_primitive()));
                    match ty {
                        TsFieldType::Nested(child) => Some(child),
                        _ => None,
                    }
                } else {
                    None
                };
                schema_stack.push(next_schema);
            }
            Instruction::PutField(key_const) => {
                let _val = schema_stack.pop();
                let recv = schema_stack.pop().flatten();
                if let Some(sid) = recv
                    && let Some((slot, _)) = schema_field_slot(ts_schemas, sid, function, key_const)
                {
                    plan.packed_set_slots.insert(pc, slot);
                }
            }
            _ => {
                let (popped, pushed) = insn.stack_effect();
                let new_len = schema_stack.len().saturating_sub(popped);
                schema_stack.truncate(new_len);
                for _ in 0..pushed {
                    schema_stack.push(None);
                }
            }
        }
    }
}
