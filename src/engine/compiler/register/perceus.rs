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
    ClosureSource, ClosureVariableName, ConstructorKind, DeclaredOwnership, EvalKind, FunctionKind,
    PerceusFallbackIssue, PerceusFunctionReport, PerceusIssueKind, PerceusReportSpan, TsFieldType,
    TsStructSchema, TsTypeHint,
};
use crate::engine::value::{JsString, PrimitiveValue};

/// Maximum operands fused into a single `ConcatN` (matches `register::CONCAT_OPERANDS`).
const MAX_CONCAT_OPERANDS: usize = 16;

/// Maximum fields lowered by `ReuseObjectLit` (`1..=32`) and override fields by
/// `ReuseSpreadLit` (`0..=32`).
const MAX_REUSE_FIELDS: usize = oxide_core::bytecode::MAX_REUSE_FIELDS;
/// Maximum fields of a `PackedStruct` schema (`1..=64`).
const MAX_PACKED_FIELDS: usize = oxide_core::bytecode::MAX_PACKED_FIELDS;

/// Maximum stack bytecode length for planning `borrow_args` on non-`PERCEUS_UNIQUE`
/// plain JS functions so giant scripts skip unnecessary fixpoint passes at compile time.
const MAX_BORROW_SCAN_LEN: usize = 512;

/// Extended stack bytecode length limit when at least one formal parameter carries
/// a TypeScript struct or array schema annotation (`PackedStruct` / `TREE_BORROW` views).
const MAX_TS_BORROW_SCAN_LEN: usize = 32_768;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SymType {
    Struct(u16),
    NullableStruct(u16),
    StructUnion { ids: [u16; 4], len: u8 },
    StructArray(u16),
    PrimitiveArray,
    Array,
}

impl SymType {
    #[inline]
    const fn from_hint(hint: TsTypeHint) -> Option<Self> {
        match hint {
            TsTypeHint::Struct(id) => Some(SymType::Struct(id)),
            TsTypeHint::NullableStruct(id) => Some(SymType::NullableStruct(id)),
            TsTypeHint::StructUnion { ids, len } => Some(SymType::StructUnion { ids, len }),
            TsTypeHint::StructArray(id) => Some(SymType::StructArray(id)),
            TsTypeHint::PrimitiveArray => Some(SymType::PrimitiveArray),
            TsTypeHint::Array => Some(SymType::Array),
            _ => None,
        }
    }

    #[inline]
    const fn from_field_type(fty: TsFieldType) -> Option<Self> {
        match fty {
            TsFieldType::Nested(id) => Some(SymType::Struct(id)),
            TsFieldType::Nullable(id) => Some(SymType::NullableStruct(id)),
            TsFieldType::Union { ids, len } => Some(SymType::StructUnion { ids, len }),
            TsFieldType::NestedArray(id) => Some(SymType::StructArray(id)),
            TsFieldType::PrimitiveArray => Some(SymType::PrimitiveArray),
            TsFieldType::Array => Some(SymType::Array),
            _ => None,
        }
    }

    #[inline]
    const fn as_struct(self) -> Option<u16> {
        match self {
            SymType::Struct(id) => Some(id),
            _ => None,
        }
    }

    #[inline]
    const fn as_struct_or_nullable(self) -> Option<u16> {
        match self {
            SymType::Struct(id) | SymType::NullableStruct(id) => Some(id),
            _ => None,
        }
    }

    #[inline]
    fn is_heap_tree(self, schemas: &[TsStructSchema]) -> bool {
        match self {
            SymType::Struct(sid) | SymType::NullableStruct(sid) => {
                schema_has_heap_children(schemas, sid)
            }
            SymType::StructUnion { .. }
            | SymType::StructArray(_)
            | SymType::PrimitiveArray
            | SymType::Array => true,
        }
    }
}

/// Kind of in-place linear array operation (`E4`, lowered to `Opcode::ReuseArrayOp`).
#[derive(Clone, Debug)]
pub(super) enum LinearArrayOpKind {
    /// `[...cand, val]` -> `array_op::PUSH`
    Push {
        val_start_pc: usize,
        val_end_pc: usize,
        end_pc: usize,
    },
    /// `cand.slice(0, -1)` -> `array_op::POP`
    Pop { end_pc: usize },
    /// `cand.toSpliced(idx, 0, val)` -> `array_op::INSERT`
    Insert {
        idx_start_pc: usize,
        idx_end_pc: usize,
        val_start_pc: usize,
        end_pc: usize,
    },
    /// `cand.toSpliced(idx, 1)` -> `array_op::REMOVE_AT`
    RemoveAt {
        idx_start_pc: usize,
        idx_end_pc: usize,
        end_pc: usize,
    },
    /// `cand.with(i, cand[j]).with(j, cand[i])` -> `array_op::SWAP`
    Swap {
        idx_i_pc: usize,
        idx_j_pc: usize,
        end_pc: usize,
    },
    /// `cand.slice(0, len)` -> `array_op::TRUNCATE`
    Truncate { len_start_pc: usize, end_pc: usize },
}

impl LinearArrayOpKind {
    #[inline]
    pub(super) const fn end_pc(&self) -> usize {
        match *self {
            LinearArrayOpKind::Push { end_pc, .. }
            | LinearArrayOpKind::Pop { end_pc }
            | LinearArrayOpKind::Insert { end_pc, .. }
            | LinearArrayOpKind::RemoveAt { end_pc, .. }
            | LinearArrayOpKind::Swap { end_pc, .. }
            | LinearArrayOpKind::Truncate { end_pc, .. } => end_pc,
        }
    }
}

/// Standalone linear array update lowered via `Opcode::ReuseArrayOp` (`E4`).
#[derive(Clone, Debug)]
pub(super) struct ReuseArrayOpPlan {
    pub(super) kind: LinearArrayOpKind,
    pub(super) candidate: ReuseCandidate,
}

impl ReuseArrayOpPlan {
    #[inline]
    pub(super) const fn end_pc(&self) -> usize {
        self.kind.end_pc()
    }
}

/// Linear update of element `idx` inside `cand.with(idx, ...)`.
#[derive(Clone, Debug)]
pub(super) enum ArrayElemUpdate {
    /// `cand.with(idx, helper(cand[idx], ...))`
    LinearCall {
        elem_get_cand_pc: usize,
        elem_get_el_pc: usize,
        call_pc: usize,
    },
    /// `cand.with(idx, { ...cand[idx], ik0: ie0, ... })`
    InlineSpread {
        elem_obj_pc: usize,
        inner_spread_pc: usize,
        inner_field_pcs: Vec<usize>,
        inner_keys: Vec<u32>,
        inner_last_pc: usize,
    },
}

/// In-place `cand.with(idx, val)` lowered via `TakeUniqueElem` + `ReuseArrayWith`.
#[derive(Clone, Debug)]
pub(super) struct ReuseArrayWithPlan {
    pub(super) get_with_pc: usize,
    pub(super) idx_end_pc: usize,
    pub(super) elem_update: Option<ArrayElemUpdate>,
    pub(super) call_pc: usize,
    pub(super) candidate: ReuseCandidate,
}

/// A nested child update inside an outer [`ReuseSpreadPlan`], lowered via
/// `TakeUniqueSlot` + (`ReuseSpreadLit` | `CallPerceus` | `ReuseArrayWith`) +
/// outer `ReuseSpreadLit(REUSE_TREE_FLAG)`.
#[derive(Clone, Debug)]
pub(super) enum NestedFieldUpdate {
    InlineSpread {
        override_idx: usize,
        parent_key: u32,
        parent_slot_hint: u8,
        alias_local: Option<u16>,
        inner_obj_pc: usize,
        inner_spread_pc: usize,
        inner_field_pcs: Vec<usize>,
        inner_keys: Vec<u32>,
        inner_last_pc: usize,
    },
    LinearCall {
        override_idx: usize,
        parent_key: u32,
        parent_slot_hint: u8,
        alias_local: Option<u16>,
        get_cand_pc: usize,
        get_field_pc: Option<usize>,
        call_pc: usize,
        argc: u16,
    },
    ArrayWith {
        override_idx: usize,
        parent_key: u32,
        parent_slot_hint: u8,
        alias_local: Option<u16>,
        get_cand_pc: usize,
        get_field_pc: Option<usize>,
        idx_end_pc: usize,
        elem_update: Option<ArrayElemUpdate>,
        call_pc: usize,
    },
    ArrayOp {
        override_idx: usize,
        parent_key: u32,
        parent_slot_hint: u8,
        alias_local: Option<u16>,
        start_pc: usize,
        cand_get_pc: usize,
        kind: LinearArrayOpKind,
    },
}

impl NestedFieldUpdate {
    #[inline]
    pub(super) fn override_idx(&self) -> usize {
        match *self {
            NestedFieldUpdate::InlineSpread { override_idx, .. }
            | NestedFieldUpdate::LinearCall { override_idx, .. }
            | NestedFieldUpdate::ArrayWith { override_idx, .. }
            | NestedFieldUpdate::ArrayOp { override_idx, .. } => override_idx,
        }
    }

    #[inline]
    pub(super) fn alias_local(&self) -> Option<u16> {
        match *self {
            NestedFieldUpdate::InlineSpread { alias_local, .. }
            | NestedFieldUpdate::LinearCall { alias_local, .. }
            | NestedFieldUpdate::ArrayWith { alias_local, .. }
            | NestedFieldUpdate::ArrayOp { alias_local, .. } => alias_local,
        }
    }
}

/// A plain `1..=64`-field object literal lowered into `Opcode::NewPackedStruct`.
#[derive(Clone, Debug)]
pub(super) struct PackedLitPlan {
    /// Index into `UnlinkedFunction::ts_schemas()`.
    pub(super) schema_idx: u16,
    /// Stack PCs of `Instruction::DefineField(k_i)` in literal order.
    pub(super) field_pcs: Vec<usize>,
    /// Allocation ownership mode (`c` operand of `NewPackedStruct`):
    /// `0` = Safe (`rc = 255`), `1` = MaybeUnique (`rc = 1`), `2` = UniqueParent (`rc = 0x81`).
    pub(super) tracked_mode: u8,
    /// Register offset from `packed_park_base`.
    pub(super) park_offset: u32,
}

/// An object spread delta update `{ ...s, k0: e0, ..., k_{K-1}: e_{K-1} }`
/// lowered into `IsUniqueSpread` + `JFalse @slow` + `ReuseSpreadLit`, with an
/// ECMA-262 `CopyData` slow path.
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
    /// Nested child updates (`k_nest: { ...cand.k_nest, ... }`, `helper(cand.k, ...)`, `cand.arr.with(...)`).
    pub(super) nested: Vec<NestedFieldUpdate>,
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
    /// Already materialized in the canonical stack temporary at `base + 1 + k`.
    PreMaterialized,
}

/// Call site `pc` (`Instruction::Call(argc)` or `Instruction::CallMethod(argc)`)
/// lowered as `MoveUnique`/`BorrowReg` + `CallPerceus`.
#[derive(Clone, Debug, Default)]
pub(super) struct PerceusCallSite {
    /// Linearly consumed argument 0 (`MoveUnique`), if any.
    /// When `None`, `CallPerceus` runs in `BORROW_ONLY` mode (`dst` is `Safe`).
    pub(super) linear_arg0: Option<PerceusSource>,
    /// Read-only borrowed arguments `(arg_index, source)` (`0 <= arg_index < 8`).
    pub(super) borrowed_args: Vec<(u8, PerceusSource)>,
    /// Bitmask of `PreMaterialized` borrowed arguments that are fresh `MaybeUnique`
    /// temporaries owned solely by this call (`perceus_call::DROP_MASK`).
    pub(super) drop_temp_mask: u8,
    /// True for tracked template-literal `"".concat(...)` (`perceus_call::UNIQUE_RETURN`).
    pub(super) unique_return: bool,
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
    /// Stack PCs of `Instruction::ArrayFrom` lowered as `Opcode::NewArray` (`c = 2`, tree parent).
    pub(super) tree_array_pcs: FxHashSet<usize>,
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
    /// Map from `cand_get_pc` (`GetArg(0)` / `GetLocal(l)`) to `ReuseArrayWithPlan`.
    pub(super) reuse_array_withs: FxHashMap<usize, ReuseArrayWithPlan>,
    /// Entry `GetArg(0); InitializeLocal(acc)` moved linearly (`MoveUnique acc, r1`).
    pub(super) move_param0_to_local: Option<(usize, usize, u16)>,
    /// `GetLocal(acc)` PCs immediately preceding `Return` in a `PERCEUS_UNIQUE` local-accumulator unit.
    pub(super) linear_return_get_pcs: FxHashSet<usize>,
    /// Map from early `Return` PC to tracked local `acc` to `DropReg` before returning.
    pub(super) drop_local_before_return: FxHashMap<usize, u16>,
    /// Map from `GetLocal`/`GetArg` PC to `PerceusSource` eagerly moved to `Entry::Canon` via `MoveUnique`.
    pub(super) eager_move_arg_pcs: FxHashMap<usize, PerceusSource>,
    /// Map from `GetLocal`/`GetArg` PC to `PerceusSource` eagerly borrowed to `Entry::Canon` via `BorrowReg`.
    pub(super) eager_borrow_arg_pcs: FxHashMap<usize, PerceusSource>,
    /// Stack PC intervals `(e_pc + 1)..call_pc` where an eager `BorrowReg` of a unique/tree value is live.
    pub(super) eager_borrow_ranges: Vec<std::ops::Range<usize>>,
    /// Map from stack PC to local registers to clear via `LoadUndefined` right before executing `pc`.
    pub(super) clear_locals_before_pc: FxHashMap<usize, Vec<u16>>,
    /// Map from `ReuseSpreadPlan` `obj_pc` to local field-alias registers cleared on fast/slow paths.
    pub(super) spread_clear_aliases: FxHashMap<usize, Vec<u16>>,
    /// Map from `start_pc` (`ArrayFrom(0)` or `GetArg`/`GetLocal`) to `ReuseArrayOpPlan` (`E4`).
    pub(super) reuse_array_ops: FxHashMap<usize, ReuseArrayOpPlan>,
    /// Map from `Instruction::CallMethod` stack PC to `PerceusCallSite` (`BORROW_ONLY | METHOD`).
    pub(super) perceus_method_calls: FxHashMap<usize, PerceusCallSite>,
    /// Stack PCs of `GetField` / `GetField2` / `GetArrayEl` after which `EscapeReg dst` is emitted (`E13.2`).
    pub(super) escape_after_read_pcs: FxHashSet<usize>,
    /// Recorded `EscapeReg` insertions on tree reads: `(read_pc, field_key_const, may_be_object)`.
    pub(super) escape_read_warnings: Vec<(usize, Option<u32>, bool)>,
    /// Resolved `DeclaredOwnership` contract for this function (`E1`).
    pub(super) declared_ownership: DeclaredOwnership,
}

/// Verifies that every branch instruction inside `start_pc..end_pc` targets
/// `start_pc..=end_pc` and no branch outside `start_pc..end_pc` jumps into
/// `(start_pc + 1)..=end_pc` (or `start_pc` when `!allow_jump_to_start`).
fn jumps_confined_to(
    code: &[Instruction],
    analysis: &Analysis,
    start_pc: usize,
    end_pc: usize,
    allow_jump_to_start: bool,
) -> bool {
    let any_label = ((start_pc + usize::from(allow_jump_to_start))..=end_pc)
        .any(|p| p < analysis.label.len() && analysis.label[p]);
    let any_branch = (start_pc..end_pc).any(|p| {
        matches!(
            code[p],
            Instruction::Goto(_)
                | Instruction::IfTrue(_)
                | Instruction::IfFalse(_)
                | Instruction::Gosub(_)
                | Instruction::Catch(_)
        )
    });
    if !any_label && !any_branch {
        return true;
    }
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
            let src_inside = pc >= start_pc && pc < end_pc;
            if src_inside {
                if t < start_pc || t > end_pc {
                    return false;
                }
            } else {
                let forbidden_dst = if allow_jump_to_start {
                    t > start_pc && t <= end_pc
                } else {
                    t >= start_pc && t <= end_pc
                };
                if forbidden_dst {
                    return false;
                }
            }
        }
    }
    true
}

fn is_allowed_expr_insn_inner(
    insn: &Instruction,
    source: Option<PerceusSource>,
    allow_alloc: bool,
) -> bool {
    if let Some(src) = source
        && insn_writes_source(insn, src)
    {
        return false;
    }
    if !allow_alloc && matches!(insn, Instruction::Object | Instruction::ArrayFrom(_)) {
        return false;
    }
    if allow_alloc
        && matches!(
            insn,
            Instruction::CopyDataProperties
                | Instruction::CopyDataPropertiesExcluded { .. }
                | Instruction::DefineFieldComputed
                | Instruction::DefineMethod { .. }
                | Instruction::DefineMethodComputed { .. }
                | Instruction::SetProto
        )
    {
        return false;
    }
    !matches!(
        insn,
        Instruction::Gosub(_)
            | Instruction::Ret
            | Instruction::Return
            | Instruction::ReturnDerived(_)
            | Instruction::Catch(_)
            | Instruction::DropCatch
            | Instruction::NipCatch
            | Instruction::FClosure(_)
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

/// Checks that `[expr_start..expr_end)` is strictly pure, non-throwing, and
/// non-observing, so evaluating it ahead of `cand[Symbol.iterator]` or method
/// lookup (`cand.slice`, `cand.toSpliced`) preserves exact JS evaluation order
/// and exception precedence.
fn is_pure_non_throwing_expr(
    code: &[Instruction],
    analysis: &Analysis,
    expr_start: usize,
    expr_end: usize,
    min_depth: u32,
    allow_alloc: bool,
) -> bool {
    if expr_start >= expr_end || expr_end >= code.len() {
        return false;
    }
    for (p, insn) in code.iter().enumerate().take(expr_end).skip(expr_start) {
        let Some(d) = analysis.depth[p] else {
            return false;
        };
        if d < min_depth {
            return false;
        }
        let allowed = matches!(
            insn,
            Instruction::Nop
                | Instruction::Undefined
                | Instruction::Null
                | Instruction::PushTrue
                | Instruction::PushFalse
                | Instruction::PushI32(_)
                | Instruction::PushConst(_)
                | Instruction::GetLocal(_)
                | Instruction::GetArg(_)
                | Instruction::Dup
                | Instruction::Drop
                | Instruction::Swap
                | Instruction::Goto(_)
                | Instruction::IfTrue(_)
                | Instruction::IfFalse(_)
                | Instruction::StrictEq
                | Instruction::StrictNeq
                | Instruction::TypeOf
                | Instruction::IsUndefinedOrNull
        ) || (allow_alloc
            && matches!(
                insn,
                Instruction::Object
                    | Instruction::DefineField(_)
                    | Instruction::ArrayFrom(_)
                    | Instruction::DefineArrayEl
            ));
        if !allowed {
            return false;
        }
    }
    jumps_confined_to(code, analysis, expr_start, expr_end, false)
}

/// Checks that `[expr_start..expr_end)` is a self-contained value expression
/// staying at `depth >= min_depth` (allowing internal ternaries / short-circuit branches).
fn is_self_contained_expr(
    code: &[Instruction],
    analysis: &Analysis,
    expr_start: usize,
    expr_end: usize,
    min_depth: u32,
    source: Option<PerceusSource>,
    allow_jump_to_start: bool,
) -> bool {
    is_self_contained_expr_with_alloc(
        code,
        analysis,
        expr_start,
        expr_end,
        min_depth,
        source,
        allow_jump_to_start,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn is_self_contained_expr_with_alloc(
    code: &[Instruction],
    analysis: &Analysis,
    expr_start: usize,
    expr_end: usize,
    min_depth: u32,
    source: Option<PerceusSource>,
    allow_jump_to_start: bool,
    allow_alloc: bool,
) -> bool {
    if expr_start >= expr_end || expr_end >= code.len() {
        return false;
    }
    for (p, insn) in code.iter().enumerate().take(expr_end).skip(expr_start) {
        let Some(d) = analysis.depth[p] else {
            return false;
        };
        if d < min_depth || !is_allowed_expr_insn_inner(insn, source, allow_alloc) {
            return false;
        }
    }
    jumps_confined_to(code, analysis, expr_start, expr_end, allow_jump_to_start)
}

/// Scans `pc` for an `N`-field plain data literal (`1 <= N <= max_fields`) with
/// no spreads, computed keys, prototypes, or methods inside it (allowing self-contained
/// branches such as ternary `cond ? a : b` inside field value expressions).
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
            };
            let expr_start = field_pcs.last().map_or(pc + 1, |&prev| prev + 1);
            if !is_self_contained_expr(code, analysis, expr_start, next, base + 1, None, false) {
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

fn schema_has_heap_children(schemas: &[TsStructSchema], schema_idx: u16) -> bool {
    schemas
        .get(usize::from(schema_idx))
        .is_some_and(|s| s.fields.iter().any(|(_, ty)| ty.may_hold_unique_heap()))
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
    if schemas.is_empty() || keys.is_empty() || keys.len() > MAX_PACKED_FIELDS {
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

/// Checks if `code[a_start..=a_end]` and `code[b_start..=b_end]` represent the
/// exact same pure index expression (`PushI32(k)` or `GetLocal(i)` / `GetArg(i)`
/// not written between `a_start` and `b_end`).
fn same_pure_index_expr(
    code: &[Instruction],
    a_start: usize,
    a_end: usize,
    b_start: usize,
    b_end: usize,
) -> bool {
    if a_start != a_end || b_start != b_end {
        return false;
    }
    match (&code[a_start], &code[b_start]) {
        (Instruction::PushI32(x), Instruction::PushI32(y)) => x == y,
        (Instruction::GetLocal(x), Instruction::GetLocal(y)) if x == y => {
            let loc = *x;
            !((a_start + 1)..b_end).any(|p| {
                insn_touches_local(&code[p], loc)
                    && !matches!(
                        code[p],
                        Instruction::GetLocal(_) | Instruction::GetLocalCheck(_)
                    )
            })
        }
        (Instruction::GetArg(x), Instruction::GetArg(y)) if x == y => {
            let arg = *x;
            !((a_start + 1)..b_end).any(
                |p| matches!(code[p], Instruction::PutArg(a) | Instruction::SetArg(a) if a == arg),
            )
        }
        _ => false,
    }
}

/// Scans `cand_expr.with(idx_expr, val_expr)` starting at `arr_expr_start`
/// (`cand` pushed on stack at `arr_base`, followed at `get_with_pc` by `GetField2("with")`,
/// `idx_expr`, `val_expr`, and `CallMethod(2)` at `call_pc`).
fn scan_array_with_core(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    arr_expr_start: usize,
    get_with_pc: usize,
    call_pc: usize,
    source: PerceusSource,
    matches_arr_expr: impl Fn(usize) -> Option<usize>,
) -> Option<(usize, Option<ArrayElemUpdate>)> {
    let code = function.code();
    let constants = function.constants();
    let len = code.len();
    let fusible = |at: usize| at < len && analysis.depth[at].is_some() && !analysis.label[at];
    let arr_base = analysis.depth[arr_expr_start]?;
    if !fusible(get_with_pc) || analysis.depth[get_with_pc] != Some(arr_base + 1) {
        return None;
    }
    let Instruction::GetField2(method_name) = code[get_with_pc] else {
        return None;
    };
    if !const_string(function, method_name).is_some_and(|s| js_str_eq_str(s, "with")) {
        return None;
    }
    if call_pc >= len
        || !matches!(code[call_pc], Instruction::CallMethod(2))
        || analysis.depth[call_pc] != Some(arr_base + 4)
    {
        return None;
    }
    // Find `idx_end_pc` where stack depth first reaches `arr_base + 3` and stays `>= arr_base + 3` up to `call_pc`.
    let idx_start = get_with_pc + 1;
    let mut idx_end_pc = None;
    for p in idx_start..call_pc {
        if analysis.depth[p + 1] == Some(arr_base + 3)
            && ((p + 1)..call_pc).all(|q| analysis.depth[q].is_some_and(|d| d >= arr_base + 3))
        {
            idx_end_pc = Some(p);
            break;
        }
    }
    let idx_end_pc = idx_end_pc?;
    if !is_pure_non_throwing_expr(
        code,
        analysis,
        idx_start,
        idx_end_pc + 1,
        arr_base + 2,
        false,
    ) {
        return None;
    }
    let val_start = idx_end_pc + 1;

    // Subcase A: `val_expr` is an inline spread `{ ...arr[idx], ik0: ie0, ... }`
    if matches!(code[val_start], Instruction::Object)
        && analysis.depth[val_start] == Some(arr_base + 3)
        && let Some(after_arr_pc) = matches_arr_expr(val_start + 1)
        && after_arr_pc + 1 < call_pc
        && same_pure_index_expr(code, idx_start, idx_end_pc, after_arr_pc, after_arr_pc)
        && fusible(after_arr_pc + 1)
        && matches!(code[after_arr_pc + 1], Instruction::GetArrayEl)
        && fusible(after_arr_pc + 2)
        && matches!(code[after_arr_pc + 2], Instruction::CopyDataProperties)
    {
        let inner_spread_pc = after_arr_pc + 2;
        let mut inner_field_pcs = Vec::new();
        let mut inner_keys = Vec::new();
        for p in (inner_spread_pc + 1)..call_pc {
            let d = analysis.depth[p]?;
            if d < arr_base + 4 {
                return None;
            }
            if d == arr_base + 5
                && let Instruction::DefineField(ik) = code[p]
            {
                let Some(PrimitiveValue::String(s)) = constants.get(ik as usize)?.as_primitive()
                else {
                    return None;
                };
                if super::is_tagged_int_atom(s) || inner_keys.len() >= MAX_REUSE_FIELDS {
                    return None;
                }
                let f_start = inner_field_pcs
                    .last()
                    .map_or(inner_spread_pc + 1, |&prev| prev + 1);
                if !is_self_contained_expr(
                    code,
                    analysis,
                    f_start,
                    p,
                    arr_base + 4,
                    Some(source),
                    false,
                ) {
                    return None;
                }
                inner_field_pcs.push(p);
                inner_keys.push(ik);
            }
        }
        let inner_last_pc = inner_field_pcs.last().copied().unwrap_or(inner_spread_pc);
        if inner_last_pc + 1 == call_pc {
            return Some((
                idx_end_pc,
                Some(ArrayElemUpdate::InlineSpread {
                    elem_obj_pc: val_start,
                    inner_spread_pc,
                    inner_field_pcs,
                    inner_keys,
                    inner_last_pc,
                }),
            ));
        }
        return None;
    }

    // Subcase B: `val_expr` is `helper(arr[idx], ...)` ending at `call_pc - 1`
    if call_pc >= val_start + 3
        && fusible(call_pc)
        && let Instruction::Call(inner_argc) = code[call_pc - 1]
        && (1..=255).contains(&inner_argc)
        && analysis.depth[call_pc - 1] == Some(arr_base + 3 + 1 + u32::from(inner_argc))
    {
        let inner_call_pc = call_pc - 1;
        let arg0_depth = arr_base + 4;
        // Locate `arr[idx]` right at `arg0_depth`
        for p in val_start..inner_call_pc {
            if analysis.depth[p] == Some(arg0_depth)
                && let Some(after_arr_pc) = matches_arr_expr(p)
                && after_arr_pc + 1 < inner_call_pc
                && same_pure_index_expr(code, idx_start, idx_end_pc, after_arr_pc, after_arr_pc)
                && fusible(after_arr_pc + 1)
                && matches!(code[after_arr_pc + 1], Instruction::GetArrayEl)
                && !((val_start)..p).any(|q| analysis.label[q])
                && !((after_arr_pc + 2)..inner_call_pc)
                    .any(|q| insn_reads_or_writes_source(&code[q], source))
                && (inner_argc == 1
                    || is_self_contained_expr(
                        code,
                        analysis,
                        after_arr_pc + 2,
                        inner_call_pc,
                        arg0_depth + 1,
                        Some(source),
                        false,
                    ))
            {
                return Some((
                    idx_end_pc,
                    Some(ArrayElemUpdate::LinearCall {
                        elem_get_cand_pc: p,
                        elem_get_el_pc: after_arr_pc + 1,
                        call_pc: inner_call_pc,
                    }),
                ));
            }
        }
    }

    // Subcase C: general value expression `cand.with(idx, expr)` (without linear `TakeUniqueElem`)
    if !((val_start)..call_pc).any(|q| insn_reads_or_writes_source(&code[q], source))
        && is_pure_non_throwing_expr(code, analysis, val_start, call_pc, arr_base + 3, true)
    {
        return Some((idx_end_pc, None));
    }
    None
}

fn scan_reuse_array_with(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    cand_get_pc: usize,
    call_pc: usize,
    candidate: ReuseCandidate,
) -> Option<ReuseArrayWithPlan> {
    let code = function.code();
    let matches_cand = |at: usize| -> Option<usize> {
        if at >= code.len() || analysis.depth[at].is_none() {
            return None;
        }
        match (candidate, &code[at]) {
            (ReuseCandidate::Param0, Instruction::GetArg(0)) => Some(at + 1),
            (
                ReuseCandidate::Local(l),
                Instruction::GetLocal(x) | Instruction::GetLocalCheck(x),
            ) if *x == l => Some(at + 1),
            _ => None,
        }
    };
    if matches_cand(cand_get_pc) != Some(cand_get_pc + 1) {
        return None;
    }
    let source = match candidate {
        ReuseCandidate::Param0 => PerceusSource::Param(0),
        ReuseCandidate::Local(l) => PerceusSource::Local(l),
    };
    let (idx_end_pc, elem_update) = scan_array_with_core(
        function,
        analysis,
        cand_get_pc,
        cand_get_pc + 1,
        call_pc,
        source,
        matches_cand,
    )?;
    Some(ReuseArrayWithPlan {
        get_with_pc: cand_get_pc + 1,
        idx_end_pc,
        elem_update,
        call_pc,
        candidate,
    })
}

/// Scans `[start_pc ..= end_pc]` for one of the 6 E4 linear in-place array operations:
/// - `[...cand, val]` (`Push`)
/// - `cand.slice(0, -1)` (`Pop`)
/// - `cand.toSpliced(idx, 0, val)` (`Insert`)
/// - `cand.toSpliced(idx, 1)` (`RemoveAt`)
/// - `cand.with(i, cand[j]).with(j, cand[i])` (`Swap`)
/// - `cand.slice(0, len)` (`Truncate`)
///
/// Returns `Some((cand_get_pc, LinearArrayOpKind))`.
fn scan_linear_array_op_core(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    start_pc: usize,
    end_pc: usize,
    _source: PerceusSource,
    forbid_cand_read_in_subexpr: impl Fn(usize, usize) -> bool,
    matches_arr_expr: impl Fn(usize) -> Option<usize>,
) -> Option<(usize, LinearArrayOpKind)> {
    let code = function.code();
    let len = code.len();
    if start_pc >= end_pc || end_pc >= len {
        return None;
    }
    let fusible = |at: usize| at < len && analysis.depth[at].is_some() && !analysis.label[at];
    let arr_base = analysis.depth[start_pc]?;

    // 1. `[...cand, val]` -> `Push`
    if matches!(code[start_pc], Instruction::ArrayFrom(0))
        && fusible(start_pc + 1)
        && matches!(code[start_pc + 1], Instruction::PushI32(0))
        && let Some(append_pc) = matches_arr_expr(start_pc + 2)
        && fusible(append_pc)
        && matches!(code[append_pc], Instruction::Append)
        && analysis.depth[append_pc] == Some(arr_base + 3)
        && end_pc >= append_pc + 4
        && fusible(end_pc - 2)
        && matches!(code[end_pc - 2], Instruction::DefineArrayEl)
        && analysis.depth[end_pc - 2] == Some(arr_base + 3)
        && fusible(end_pc - 1)
        && matches!(code[end_pc - 1], Instruction::Inc)
        && fusible(end_pc)
        && matches!(code[end_pc], Instruction::Drop)
        && !forbid_cand_read_in_subexpr(append_pc + 1, end_pc - 2)
        && is_pure_non_throwing_expr(
            code,
            analysis,
            append_pc + 1,
            end_pc - 2,
            arr_base + 2,
            true,
        )
    {
        return Some((
            start_pc + 2,
            LinearArrayOpKind::Push {
                val_start_pc: append_pc + 1,
                val_end_pc: end_pc - 3,
                end_pc,
            },
        ));
    }

    // Remaining 5 operations start with `matches_arr_expr(start_pc) -> get_m_pc`.
    let get_m_pc = matches_arr_expr(start_pc)?;
    if !fusible(get_m_pc) || analysis.depth[get_m_pc] != Some(arr_base + 1) {
        return None;
    }
    let Instruction::GetField2(method_const) = code[get_m_pc] else {
        return None;
    };
    let method_str = const_string(function, method_const)?;

    // 2. `cand.with(i, cand[j]).with(j, cand[i])` -> `Swap`
    if js_str_eq_str(method_str, "with")
        && fusible(end_pc)
        && matches!(code[end_pc], Instruction::CallMethod(2))
    {
        let idx_i_pc = get_m_pc + 1;
        if idx_i_pc + 4 < end_pc
            && fusible(idx_i_pc)
            && let Some(after_arr2) = matches_arr_expr(idx_i_pc + 1)
            && after_arr2 + 2 < end_pc
        {
            let idx_j_pc = after_arr2;
            let get_el1_pc = idx_j_pc + 1;
            let call1_pc = idx_j_pc + 2;
            let get_w2_pc = idx_j_pc + 3;
            let idx_j2_pc = idx_j_pc + 4;
            if fusible(idx_j_pc)
                && fusible(get_el1_pc)
                && matches!(code[get_el1_pc], Instruction::GetArrayEl)
                && fusible(call1_pc)
                && matches!(code[call1_pc], Instruction::CallMethod(2))
                && analysis.depth[call1_pc] == Some(arr_base + 4)
                && fusible(get_w2_pc)
                && let Instruction::GetField2(m2) = code[get_w2_pc]
                && const_string(function, m2).is_some_and(|s| js_str_eq_str(s, "with"))
                && idx_j2_pc + 1 < end_pc
                && fusible(idx_j2_pc)
                && same_pure_index_expr(code, idx_j_pc, idx_j_pc, idx_j2_pc, idx_j2_pc)
                && let Some(after_arr3) = matches_arr_expr(idx_j2_pc + 1)
                && after_arr3 + 2 == end_pc
            {
                let idx_i2_pc = after_arr3;
                if fusible(idx_i2_pc)
                    && same_pure_index_expr(code, idx_i_pc, idx_i_pc, idx_i2_pc, idx_i2_pc)
                    && fusible(idx_i2_pc + 1)
                    && matches!(code[idx_i2_pc + 1], Instruction::GetArrayEl)
                    && analysis.depth[end_pc] == Some(arr_base + 4)
                {
                    return Some((
                        start_pc,
                        LinearArrayOpKind::Swap {
                            idx_i_pc,
                            idx_j_pc,
                            end_pc,
                        },
                    ));
                }
            }
        }
    }

    // 3 & 4. `cand.slice(0, -1)` -> `Pop`, `cand.slice(0, len)` -> `Truncate`
    if js_str_eq_str(method_str, "slice")
        && end_pc >= get_m_pc + 3
        && fusible(get_m_pc + 1)
        && matches!(code[get_m_pc + 1], Instruction::PushI32(0))
        && fusible(end_pc)
        && matches!(code[end_pc], Instruction::CallMethod(2))
        && analysis.depth[end_pc] == Some(arr_base + 4)
    {
        if (end_pc == get_m_pc + 3
            && fusible(get_m_pc + 2)
            && matches!(code[get_m_pc + 2], Instruction::PushI32(-1)))
            || (end_pc == get_m_pc + 4
                && fusible(get_m_pc + 2)
                && fusible(get_m_pc + 3)
                && matches!(code[get_m_pc + 2], Instruction::PushI32(1))
                && matches!(code[get_m_pc + 3], Instruction::Neg))
        {
            return Some((start_pc, LinearArrayOpKind::Pop { end_pc }));
        }
        let len_start_pc = get_m_pc + 2;
        if !forbid_cand_read_in_subexpr(len_start_pc, end_pc)
            && is_pure_non_throwing_expr(code, analysis, len_start_pc, end_pc, arr_base + 3, false)
        {
            return Some((
                start_pc,
                LinearArrayOpKind::Truncate {
                    len_start_pc,
                    end_pc,
                },
            ));
        }
    }

    // 5 & 6. `cand.toSpliced(idx, 1)` -> `RemoveAt`, `cand.toSpliced(idx, 0, val)` -> `Insert`
    if js_str_eq_str(method_str, "toSpliced") && fusible(end_pc) {
        if matches!(code[end_pc], Instruction::CallMethod(2))
            && end_pc >= get_m_pc + 3
            && analysis.depth[end_pc] == Some(arr_base + 4)
            && fusible(end_pc - 1)
            && matches!(code[end_pc - 1], Instruction::PushI32(1))
            && analysis.depth[end_pc - 1] == Some(arr_base + 3)
        {
            let idx_start_pc = get_m_pc + 1;
            let idx_end_pc = end_pc - 2;
            if !forbid_cand_read_in_subexpr(idx_start_pc, end_pc - 1)
                && is_pure_non_throwing_expr(
                    code,
                    analysis,
                    idx_start_pc,
                    end_pc - 1,
                    arr_base + 2,
                    false,
                )
            {
                return Some((
                    start_pc,
                    LinearArrayOpKind::RemoveAt {
                        idx_start_pc,
                        idx_end_pc,
                        end_pc,
                    },
                ));
            }
        } else if matches!(code[end_pc], Instruction::CallMethod(3))
            && end_pc >= get_m_pc + 4
            && analysis.depth[end_pc] == Some(arr_base + 5)
        {
            let idx_start_pc = get_m_pc + 1;
            let mut found_zero = None;
            for (p, insn) in code.iter().enumerate().take(end_pc - 1).skip(get_m_pc + 2) {
                if fusible(p)
                    && matches!(insn, Instruction::PushI32(0))
                    && analysis.depth[p] == Some(arr_base + 3)
                    && ((p + 1)..end_pc)
                        .all(|q| analysis.depth[q].is_some_and(|d| d >= arr_base + 4))
                {
                    found_zero = Some(p);
                    break;
                }
            }
            if let Some(zero_pc) = found_zero {
                let idx_end_pc = zero_pc - 1;
                let val_start_pc = zero_pc + 1;
                if !forbid_cand_read_in_subexpr(idx_start_pc, zero_pc)
                    && !forbid_cand_read_in_subexpr(val_start_pc, end_pc)
                    && is_pure_non_throwing_expr(
                        code,
                        analysis,
                        idx_start_pc,
                        zero_pc,
                        arr_base + 2,
                        false,
                    )
                    && is_pure_non_throwing_expr(
                        code,
                        analysis,
                        val_start_pc,
                        end_pc,
                        arr_base + 4,
                        true,
                    )
                {
                    return Some((
                        start_pc,
                        LinearArrayOpKind::Insert {
                            idx_start_pc,
                            idx_end_pc,
                            val_start_pc,
                            end_pc,
                        },
                    ));
                }
            }
        }
    }

    None
}

fn scan_reuse_array_op(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    start_pc: usize,
    end_pc: usize,
    candidate: ReuseCandidate,
) -> Option<(usize, ReuseArrayOpPlan)> {
    let code = function.code();
    let matches_cand = |at: usize| -> Option<usize> {
        if at >= code.len() || analysis.depth[at].is_none() {
            return None;
        }
        match (candidate, &code[at]) {
            (ReuseCandidate::Param0, Instruction::GetArg(0)) => Some(at + 1),
            (
                ReuseCandidate::Local(l),
                Instruction::GetLocal(x) | Instruction::GetLocalCheck(x),
            ) if *x == l => Some(at + 1),
            _ => None,
        }
    };
    let source = match candidate {
        ReuseCandidate::Param0 => PerceusSource::Param(0),
        ReuseCandidate::Local(l) => PerceusSource::Local(l),
    };
    let forbid_read =
        |a: usize, b: usize| (a..b).any(|p| insn_reads_or_writes_source(&code[p], source));
    let (cand_get_pc, kind) = scan_linear_array_op_core(
        function,
        analysis,
        start_pc,
        end_pc,
        source,
        forbid_read,
        matches_cand,
    )?;
    Some((cand_get_pc, ReuseArrayOpPlan { kind, candidate }))
}

fn insn_reads_or_writes_source(insn: &Instruction, source: PerceusSource) -> bool {
    insn_writes_source(insn, source)
        || match source {
            PerceusSource::Param(p) => matches!(*insn, Instruction::GetArg(a) if a == p),
            PerceusSource::Local(l) => {
                matches!(*insn, Instruction::GetLocal(x) | Instruction::GetLocalCheck(x) if x == l)
            }
            PerceusSource::PreMaterialized => false,
        }
}

/// Scans `pc` (`Instruction::Object`) for `{ ...candidate, k0: e0, ..., k_{K-1}: e_{K-1} }`
/// (`0 <= K <= max_overrides`), supporting internal ternaries/branches, local read-only
/// field aliases (`const w = candidate.k`), and multiple nested child updates:
/// - `k: { ...candidate.k, ik0: ie0, ... }` (`InlineSpread`)
/// - `k: helper(candidate.k, ...)` (`LinearCall`)
/// - `k: candidate.k.with(idx, ...)` (`ArrayWith`)
#[allow(clippy::too_many_arguments)]
fn scan_spread_reuse_literal(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    pc: usize,
    max_overrides: usize,
    candidate: ReuseCandidate,
    allow_nested: bool,
    cand_schema: Option<u16>,
    field_aliases: &FxHashMap<u16, u32>,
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
    let same_key = |a: u32, b: u32| {
        a == b
            || const_string(function, a)
                .zip(const_string(function, b))
                .is_some_and(|(sa, sb)| sa == sb)
    };
    // Matches either `cand.field` (`(Some(get_field_pc), parent_key, None)`) or
    // `alias_local` (`(None, parent_key, Some(alias_local))`) starting at `at`.
    let match_child_proj = |at: usize| -> Option<(usize, Option<usize>, u32, Option<u16>)> {
        if at < len && analysis.depth[at].is_some() {
            if matches_cand(&code[at])
                && fusible(at + 1)
                && let Instruction::GetField(pk) = code[at + 1]
            {
                return Some((at + 2, Some(at + 1), pk, None));
            }
            if let Instruction::GetLocal(al) | Instruction::GetLocalCheck(al) = code[at]
                && let Some(&pk) = field_aliases.get(&al)
            {
                return Some((at + 1, None, pk, Some(al)));
            }
        }
        None
    };

    let source = match candidate {
        ReuseCandidate::Param0 => PerceusSource::Param(0),
        ReuseCandidate::Local(l) => PerceusSource::Local(l),
    };
    let mut field_pcs = Vec::with_capacity(max_overrides);
    let mut keys = Vec::with_capacity(max_overrides);
    let mut nested: Vec<NestedFieldUpdate> = Vec::new();
    let mut taken_parent_keys: Vec<u32> = Vec::new();

    // First scan outer `DefineField` PCs in `[pc + 3 .. end]`.
    let mut scan = pc + 3;
    while scan < len {
        let depth = analysis.depth[scan]?;
        if depth <= base {
            break;
        }
        let insn = &code[scan];
        if depth == base + 2
            && let Instruction::DefineField(name) = *insn
        {
            if keys.len() >= max_overrides || keys.iter().any(|&prev| same_key(prev, name)) {
                return None;
            }
            let Some(PrimitiveValue::String(s)) = constants.get(name as usize)?.as_primitive()
            else {
                return None;
            };
            if super::is_tagged_int_atom(s) {
                return None;
            }
            field_pcs.push(scan);
            keys.push(name);
            scan += 1;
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
        scan += 1;
    }

    let last_pc = field_pcs.last().copied().unwrap_or(pc + 2);
    if !jumps_confined_to(code, analysis, pc + 3, last_pc, false) {
        return None;
    }

    // Classify each outer override `[expr_start .. field_pc)` in order.
    for (override_idx, (&field_pc, &outer_key)) in field_pcs.iter().zip(keys.iter()).enumerate() {
        let expr_start = if override_idx == 0 {
            pc + 3
        } else {
            field_pcs[override_idx - 1] + 1
        };
        if expr_start >= field_pc {
            return None;
        }
        // Ensure no already-taken `LinearCall` / `ArrayWith` child field (or its alias)
        // is read in a subsequent override expression!
        for prev_pk in &taken_parent_keys {
            for p in expr_start..field_pc {
                if matches_cand(&code[p])
                    && p + 1 < field_pc
                    && let Instruction::GetField(rk) = code[p + 1]
                    && same_key(rk, *prev_pk)
                {
                    return None;
                }
                if let Instruction::GetLocal(al) | Instruction::GetLocalCheck(al) = code[p]
                    && field_aliases
                        .get(&al)
                        .is_some_and(|&ak| same_key(ak, *prev_pk))
                {
                    return None;
                }
            }
        }

        let (parent_slot_hint, parent_is_shared) = cand_schema
            .and_then(|sid| schema_field_slot(function.ts_schemas(), sid, function, outer_key))
            .map_or((0xffu8, false), |(slot, fty)| {
                (slot, matches!(fty, TsFieldType::Shared))
            });
        let allow_nested_field = allow_nested && !parent_is_shared;

        // Try Nested Pattern 1: `outer_key: { ...cand.outer_key, ik0: ie0, ... }` (or `{ ...alias, ... }`)
        if allow_nested_field
            && matches!(code[expr_start], Instruction::Object)
            && analysis.depth[expr_start] == Some(base + 1)
            && fusible(expr_start + 1)
            && let Some((after_proj, _, pk, alias_local)) = match_child_proj(expr_start + 1)
            && same_key(pk, outer_key)
            && fusible(after_proj)
            && matches!(code[after_proj], Instruction::CopyDataProperties)
            && fusible(field_pc)
        {
            let inner_spread_pc = after_proj;
            let mut inner_field_pcs = Vec::new();
            let mut inner_keys = Vec::new();
            let mut valid_inner = true;
            for p in (inner_spread_pc + 1)..field_pc {
                let Some(id) = analysis.depth[p] else {
                    valid_inner = false;
                    break;
                };
                if id <= base + 1 {
                    valid_inner = false;
                    break;
                }
                if id == base + 3
                    && let Instruction::DefineField(ik) = code[p]
                {
                    let Some(PrimitiveValue::String(s)) =
                        constants.get(ik as usize)?.as_primitive()
                    else {
                        valid_inner = false;
                        break;
                    };
                    if super::is_tagged_int_atom(s) || inner_keys.len() >= max_overrides {
                        valid_inner = false;
                        break;
                    }
                    let in_start = inner_field_pcs
                        .last()
                        .map_or(inner_spread_pc + 1, |&prev| prev + 1);
                    if !is_self_contained_expr(
                        code,
                        analysis,
                        in_start,
                        p,
                        base + 2,
                        Some(source),
                        false,
                    ) {
                        valid_inner = false;
                        break;
                    }
                    inner_field_pcs.push(p);
                    inner_keys.push(ik);
                } else {
                    let (popped, _) = code[p].stack_effect();
                    if popped as u32 >= id - (base + 1) {
                        valid_inner = false;
                        break;
                    }
                }
            }
            let inner_last_pc = inner_field_pcs.last().copied().unwrap_or(inner_spread_pc);
            let alias_dead_ok =
                alias_local.is_none_or(|al| !liveness.is_local_live_out(inner_last_pc, al));
            if valid_inner && inner_last_pc + 1 == field_pc && alias_dead_ok {
                taken_parent_keys.push(outer_key);
                nested.push(NestedFieldUpdate::InlineSpread {
                    override_idx,
                    parent_key: outer_key,
                    parent_slot_hint,
                    alias_local,
                    inner_obj_pc: expr_start,
                    inner_spread_pc,
                    inner_field_pcs,
                    inner_keys,
                    inner_last_pc,
                });
                continue;
            }
        }

        // Try Nested Pattern 1b: `outer_key: [...cand.outer_key, v]` / `.slice(0, ...)` / `.toSpliced(...)` / `.with(i, ...).with(j, ...)` (`E4`)
        if allow_nested_field && field_pc >= expr_start + 4 && fusible(field_pc) {
            let proj_probe_pc = if matches!(code[expr_start], Instruction::ArrayFrom(0)) {
                expr_start + 2
            } else {
                expr_start
            };
            if let Some((_, _, pk_probe, alias_probe)) = match_child_proj(proj_probe_pc)
                && same_key(pk_probe, outer_key)
                && let Some((cand_get_pc, kind)) = scan_linear_array_op_core(
                    function,
                    analysis,
                    expr_start,
                    field_pc - 1,
                    source,
                    |a, b| {
                        (a..b).any(|q| {
                            (matches_cand(&code[q])
                                && q + 1 < b
                                && matches!(code[q + 1], Instruction::GetField(rk) if same_key(rk, outer_key)))
                                || matches!(code[q], Instruction::GetLocal(al) | Instruction::GetLocalCheck(al) if alias_probe == Some(al))
                        })
                    },
                    |at| {
                        let (end_at, _, pk2, al2) = match_child_proj(at)?;
                        (same_key(pk2, outer_key) && al2 == alias_probe).then_some(end_at)
                    },
                )
                && alias_probe.is_none_or(|al| !liveness.is_local_live_out(field_pc - 1, al))
            {
                taken_parent_keys.push(outer_key);
                nested.push(NestedFieldUpdate::ArrayOp {
                    override_idx,
                    parent_key: outer_key,
                    parent_slot_hint,
                    alias_local: alias_probe,
                    start_pc: expr_start,
                    cand_get_pc,
                    kind,
                });
                continue;
            }
        }

        // Try Nested Pattern 2: `outer_key: cand.outer_key.with(idx, ...)`
        if allow_nested_field
            && field_pc >= expr_start + 4
            && fusible(field_pc)
            && matches!(code[field_pc - 1], Instruction::CallMethod(2))
            && let Some((after_proj, get_field_pc, pk, alias_local)) = match_child_proj(expr_start)
            && same_key(pk, outer_key)
            && let Some((idx_end_pc, elem_update)) = scan_array_with_core(
                function,
                analysis,
                expr_start,
                after_proj,
                field_pc - 1,
                source,
                |at| {
                    let (end_at, _, pk2, al2) = match_child_proj(at)?;
                    (same_key(pk2, outer_key) && al2 == alias_local).then_some(end_at)
                },
            )
            && alias_local.is_none_or(|al| !liveness.is_local_live_out(field_pc - 1, al))
        {
            taken_parent_keys.push(outer_key);
            nested.push(NestedFieldUpdate::ArrayWith {
                override_idx,
                parent_key: outer_key,
                parent_slot_hint,
                alias_local,
                get_cand_pc: expr_start,
                get_field_pc,
                idx_end_pc,
                elem_update,
                call_pc: field_pc - 1,
            });
            continue;
        }

        // Try Nested Pattern 3: `outer_key: helper(cand.outer_key, arg1, ...)`
        if allow_nested_field
            && field_pc >= expr_start + 2
            && fusible(field_pc)
            && let Instruction::Call(argc) = code[field_pc - 1]
            && (1..=255).contains(&argc)
            && analysis.depth[field_pc - 1] == Some(base + 1 + 1 + u32::from(argc))
        {
            let call_pc = field_pc - 1;
            let arg0_depth = base + 2;
            let mut found_call = None;
            for p in expr_start..call_pc {
                if analysis.depth[p] == Some(arg0_depth)
                    && !((expr_start)..=p).any(|q| q > expr_start && analysis.label[q])
                    && let Some((after_proj, get_field_pc, pk, alias_local)) = match_child_proj(p)
                    && same_key(pk, outer_key)
                    && !((after_proj)..call_pc).any(|q| {
                        (matches_cand(&code[q])
                            && q + 1 < call_pc
                            && matches!(code[q + 1], Instruction::GetField(rk) if same_key(rk, outer_key)))
                            || matches!(code[q], Instruction::GetLocal(al) | Instruction::GetLocalCheck(al) if alias_local == Some(al))
                            || insn_writes_source(&code[q], source)
                    })
                    && (argc == 1
                        || is_self_contained_expr(
                            code,
                            analysis,
                            after_proj,
                            call_pc,
                            arg0_depth + 1,
                            Some(source),
                            false,
                        ))
                    && alias_local.is_none_or(|al| !liveness.is_local_live_out(call_pc, al))
                {
                    found_call = Some((p, get_field_pc, alias_local));
                    break;
                }
            }
            if let Some((get_cand_pc, get_field_pc, alias_local)) = found_call {
                taken_parent_keys.push(outer_key);
                nested.push(NestedFieldUpdate::LinearCall {
                    override_idx,
                    parent_key: outer_key,
                    parent_slot_hint,
                    alias_local,
                    get_cand_pc,
                    get_field_pc,
                    call_pc,
                    argc,
                });
                continue;
            }
        }

        // Plain override expression `outer_key: expr` (with optional internal ternaries/branches).
        if !is_self_contained_expr(
            code,
            analysis,
            expr_start,
            field_pc,
            base + 1,
            Some(source),
            false,
        ) {
            return None;
        }
    }

    if !nested.is_empty() {
        if nested.len() > 1 && nested.iter().any(|n| n.alias_local().is_some()) {
            return None;
        }
        let max_inner = nested
            .iter()
            .map(|n| match n {
                NestedFieldUpdate::InlineSpread { inner_keys, .. } => inner_keys.len().max(1) + 1,
                NestedFieldUpdate::ArrayWith {
                    elem_update: Some(ArrayElemUpdate::InlineSpread { inner_keys, .. }),
                    ..
                } => inner_keys.len().max(1) + 3,
                NestedFieldUpdate::ArrayWith { .. } | NestedFieldUpdate::ArrayOp { .. } => 3,
                NestedFieldUpdate::LinearCall { .. } => 0,
            })
            .max()
            .unwrap_or(0);
        if keys.len() + max_inner > max_overrides {
            return None;
        }
    }

    let tree_mode = !nested.is_empty();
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
/// its `(field_define_pc, key_const)` pairs (`1..=64` distinct string keys).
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

    for (next, insn) in code.iter().enumerate().skip(pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            break;
        }
        if next == val_start && !fields.is_empty() && matches!(insn, Instruction::Goto(_)) {
            break;
        }
        if depth == base + 2
            && let Instruction::DefineField(name) = *insn
        {
            fields.push((next, name));
            if fields.len() > MAX_PACKED_FIELDS {
                return None;
            }
            val_start = next + 1;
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

    let last_define_pc = fields.last().unwrap().0;
    let lit_range = (pc + 1)..=last_define_pc;
    for p in lit_range.clone() {
        if analysis.depth[p].is_none() || analysis.regions[p] != region {
            return None;
        }
        match code[p] {
            Instruction::Goto(t) | Instruction::IfTrue(t) | Instruction::IfFalse(t) => {
                if (t as usize) <= p {
                    return None;
                }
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

    // Check that each field's expression `[expr_start .. def_pc)` has self-contained
    // forward-only jumps and no external jump/gosub enters the literal span.
    for (i, &(def_pc, _)) in fields.iter().enumerate() {
        let expr_start = if i == 0 { pc + 1 } else { fields[i - 1].0 + 1 };
        if expr_start >= def_pc
            || analysis.depth[expr_start] != Some(base + 1)
            || analysis.label[expr_start]
            || !jumps_confined_to(code, analysis, expr_start, def_pc, false)
        {
            return None;
        }
    }
    for (src_pc, insn) in code.iter().enumerate() {
        if analysis.depth[src_pc].is_some()
            && matches!(*insn, Instruction::Gosub(_))
            && lit_range.contains(&(src_pc + 1))
        {
            return None;
        }
    }
    let mut seen = Vec::with_capacity(fields.len());
    for &(_, name) in &fields {
        let Some(PrimitiveValue::String(s)) = constants.get(name as usize)?.as_primitive() else {
            return None;
        };
        if super::is_tagged_int_atom(s) || seen.contains(&name) {
            return None;
        };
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

fn find_expr_start_across_branches(
    analysis: &Analysis,
    end_pc: usize,
    target_depth: u32,
) -> Option<usize> {
    for pc in (0..=end_pc).rev() {
        let d = analysis.depth[pc]?;
        if d == target_depth {
            return Some(pc);
        }
        if d < target_depth {
            return None;
        }
    }
    None
}

/// Finds the instruction `use_pc > get_pc` that pops the top stack value pushed
/// by `code[get_pc]`, requiring no labels along `(get_pc + 1)..=use_pc`.
fn find_stack_consumer(
    code: &[Instruction],
    analysis: &Analysis,
    get_pc: usize,
) -> Option<(usize, u32)> {
    let in_depth = analysis.depth[get_pc]?;
    let (pop0, push0) = code.get(get_pc)?.stack_effect();
    if push0 == 0 {
        return None;
    }
    let base = (in_depth + push0 as u32).checked_sub(pop0 as u32 + 1)?;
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

fn find_stack_consumer_across_branches(
    code: &[Instruction],
    analysis: &Analysis,
    get_pc: usize,
) -> Option<(usize, u32)> {
    let in_depth = analysis.depth[get_pc]?;
    let (pop0, push0) = code.get(get_pc)?.stack_effect();
    if push0 == 0 {
        return None;
    }
    let base = (in_depth + push0 as u32).checked_sub(pop0 as u32 + 1)?;
    for (next, insn) in code.iter().enumerate().skip(get_pc + 1) {
        let Some(depth) = analysis.depth[next] else {
            continue;
        };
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

fn find_stack_consumer_allowing_arg_branches(
    code: &[Instruction],
    analysis: &Analysis,
    get_pc: usize,
) -> Option<(usize, u32)> {
    if let Some(res) = find_stack_consumer(code, analysis, get_pc) {
        return Some(res);
    }
    let base = analysis.depth[get_pc]?;
    for (next, insn) in code.iter().enumerate().skip(get_pc + 1) {
        let depth = analysis.depth[next]?;
        if depth <= base {
            return None;
        }
        let (popped, _) = insn.stack_effect();
        if popped as u32 >= depth - base {
            if matches!(insn, Instruction::Call(_))
                && is_self_contained_expr(code, analysis, get_pc + 1, next, base + 1, None, false)
            {
                return Some((next, depth - base));
            }
            return None;
        }
    }
    None
}

/// Verifies that `(start..end)` between an eager `BorrowReg` of a unique/tree value
/// and its consuming `CallPerceus` contains only pure, non-escaping, non-mutating ops
/// (e.g., ternaries `cond ? a : b`, `&&`, `||`, `??`, comparisons, scalar/field reads),
/// so no `MoveUnique`/`DropReg`/`Reuse*`/`EscapeReg` can conflict with the live borrow.
fn is_safe_eager_borrow_arg_range(code: &[Instruction], start: usize, end: usize) -> bool {
    if start >= end || end > code.len() {
        return false;
    }
    code[start..end].iter().all(|insn| {
        !matches!(
            insn,
            Instruction::Call(_)
                | Instruction::CallMethod(_)
                | Instruction::Construct(_)
                | Instruction::ConstructSuper(_)
                | Instruction::ApplySuper
                | Instruction::Object
                | Instruction::ArrayFrom(_)
                | Instruction::PutLocal(_)
                | Instruction::InitializeLocal(_)
                | Instruction::PutLocalCheck(_)
                | Instruction::SetLocal(_)
                | Instruction::SetLocalCheck(_)
                | Instruction::SetLocalUninitialized(_)
                | Instruction::CloseLocal(_)
                | Instruction::InitializeDerivedLocal(_)
                | Instruction::PutArg(_)
                | Instruction::SetArg(_)
                | Instruction::PutVar(_)
                | Instruction::PutVarInit(_)
                | Instruction::PutVarRef(_)
                | Instruction::SetVarRef(_)
                | Instruction::PutVarRefCheck(_)
                | Instruction::PutField(_)
                | Instruction::PutArrayEl
                | Instruction::Delete
                | Instruction::Throw
                | Instruction::ThrowReadOnly(_)
                | Instruction::ThrowRedeclaration(_)
                | Instruction::ThrowDeleteSuper
        )
    })
}

/// Checks whether any instruction in `start..end` is a label or triggers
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
    BorrowCall {
        call_pc: usize,
        arg_idx: u8,
        eager_get_pc: Option<usize>,
    },
    /// Direct argument `arg_idx` (`0..8`) to `Instruction::CallMethod(argc)` (`1..=8`).
    BorrowMethodCall { call_pc: usize, arg_idx: u8 },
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

    let (use_pc, rel) = find_stack_consumer_allowing_arg_branches(code, analysis, get_pc)?;
    if ((get_pc + 1)..use_pc).any(|k| insn_writes_source(&code[k], source)) {
        return None;
    }
    let has_mat = range_has_materialize(code, analysis, get_pc + 1, use_pc);
    if has_mat
        && !(matches!(code[use_pc], Instruction::Call(_))
            && matches!(source, PerceusSource::Param(_) | PerceusSource::Local(_)))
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
        // Borrowed parameter passed to `+` / `ConcatN` (`validate.rs` checks `check_safe_or_borrowed`).
        (I::Add, 1 | 2) if matches!(source, PerceusSource::Param(_)) => Some(NonEscapeUse::Read {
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
        (I::Call(argc), rel)
            if (1..=255).contains(argc)
                && rel >= 1
                && rel <= u32::from(*argc)
                && (u32::from(*argc) - rel) < 8 =>
        {
            let arg_idx = (u32::from(*argc) - rel) as u8;
            Some(NonEscapeUse::BorrowCall {
                call_pc: use_pc,
                arg_idx,
                eager_get_pc: has_mat.then_some(get_pc),
            })
        }
        (I::CallMethod(argc), rel)
            if !has_mat
                && matches!(source, PerceusSource::Param(_))
                && (1..=255).contains(argc)
                && rel >= 1
                && rel <= u32::from(*argc)
                && (u32::from(*argc) - rel) < 8 =>
        {
            let arg_idx = (u32::from(*argc) - rel) as u8;
            Some(NonEscapeUse::BorrowMethodCall {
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
        if existing.linear_arg0.is_some() {
            if arg_idx == 0
                || source == PerceusSource::PreMaterialized
                || existing.linear_arg0 == Some(source)
            {
                return false;
            }
            if plan.tree_return_calls.contains(&call_pc)
                && !matches!(source, PerceusSource::Param(_))
            {
                return false;
            }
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

fn can_merge_method_borrow_call(plan: &PerceusPlan, call_pc: usize, arg_idx: u8) -> bool {
    plan.perceus_method_calls
        .get(&call_pc)
        .is_none_or(|existing| !existing.borrowed_args.iter().any(|&(k, _)| k == arg_idx))
}

fn merge_method_borrow_call(
    plan: &mut PerceusPlan,
    call_pc: usize,
    arg_idx: u8,
    source: PerceusSource,
) {
    let site = plan.perceus_method_calls.entry(call_pc).or_default();
    site.borrowed_args.push((arg_idx, source));
}

/// Resolves `DeclaredOwnership` for `function`: checks inline directive pragmas
/// (`"use perceus tree-unique"` / `"use perceus tree-borrow"`) first, then explicit
/// `(fn_name, ownership)` entries from `CompileOptions` / `EvalOptions`.
fn resolve_declared_ownership(
    function: &UnlinkedFunction,
    inferred_name: Option<&JsString>,
    declared_map: &[(String, DeclaredOwnership)],
) -> DeclaredOwnership {
    let code = function.code();
    let mut pc = 0usize;
    while pc < code.len() {
        match code[pc] {
            Instruction::Nop | Instruction::SetLocalUninitialized(_) => pc += 1,
            Instruction::PushConst(c)
                if pc + 1 < code.len() && matches!(code[pc + 1], Instruction::Drop) =>
            {
                if let Some(s) = const_string(function, c) {
                    if js_str_eq_str(s, "use perceus tree-unique") {
                        return DeclaredOwnership::TreeUniqueInOut;
                    }
                    if js_str_eq_str(s, "use perceus tree-borrow") {
                        return DeclaredOwnership::TreeBorrow;
                    }
                } else {
                    break;
                }
                pc += 2;
            }
            _ => break,
        }
    }
    if !declared_map.is_empty()
        && let Some(name_js) = function
            .func_name()
            .filter(|n| !n.is_empty())
            .or(inferred_name)
    {
        for (target_name, ownership) in declared_map.iter().rev() {
            if js_str_eq_str(name_js, target_name) {
                return *ownership;
            }
        }
    }
    DeclaredOwnership::Inferred
}

fn can_merge_linear_call(plan: &PerceusPlan, call_pc: usize, source: PerceusSource) -> bool {
    if let Some(existing) = plan.perceus_calls.get(&call_pc) {
        if existing.linear_arg0.is_some() || existing.drop_temp_mask != 0 || existing.unique_return
        {
            return false;
        }
        if existing.borrowed_args.iter().any(|&(k, s)| {
            k == 0
                || s == PerceusSource::PreMaterialized
                || (source != PerceusSource::PreMaterialized && s == source)
        }) {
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

/// Fast pre-scan of a child function's read-only `borrow_args` bitmask so
/// forward-referenced functions and ES Module sibling functions can emit
/// `CallPerceus` (`BORROW_ONLY`) without duplicate analysis passes.
#[allow(clippy::too_many_arguments)]
pub(super) fn preview_borrow_args(
    function: &UnlinkedFunction,
    inferred_name: Option<&JsString>,
    declared_map: &[(String, DeclaredOwnership)],
    analysis: &Analysis,
    liveness: &Liveness,
    captured_arguments: &[bool],
    no_spilled_temps: bool,
    known_borrow_names: &FxHashMap<JsString, u8>,
    parent_closure_borrows: &FxHashMap<u16, u8>,
    parent_local_borrows: &FxHashMap<u16, u8>,
) -> u8 {
    let metadata = function.metadata();
    let code = function.code();
    let is_script_or_module =
        metadata.is_module || (function.func_name().is_none() && metadata.argument_count == 0);
    if is_script_or_module
        || metadata.argument_count == 0
        || !no_spilled_temps
        || (liveness.is_empty() && (metadata.local_count > 0 || metadata.argument_count > 0))
        || metadata.eval_kind != EvalKind::None
        || metadata.function_kind != FunctionKind::Normal
        || metadata.constructor_kind == ConstructorKind::Derived
        || function
            .func_name()
            .is_some_and(|n| js_str_eq_str(n, "__pui_bundle"))
        || code
            .iter()
            .any(|i| matches!(i, Instruction::Arguments(_) | Instruction::Rest(_)))
    {
        return 0;
    }
    let inline_decl = resolve_declared_ownership(function, inferred_name, declared_map);
    if inline_decl == DeclaredOwnership::TreeUniqueInOut {
        return 0;
    }
    let has_ts_param = (0..usize::from(metadata.argument_count).min(8))
        .any(|i| SymType::from_hint(metadata.ts_param_hints[i]).is_some())
        || inline_decl == DeclaredOwnership::TreeBorrow;
    let limit = if has_ts_param {
        MAX_TS_BORROW_SCAN_LEN
    } else {
        MAX_BORROW_SCAN_LEN
    };
    if code.len() > limit {
        return 0;
    }
    let mut preview_closures = FxHashMap::default();
    let mut preview_locals = FxHashMap::default();
    for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
        match cv.source {
            ClosureSource::ParentClosure(parent_cv) => {
                if let Some(&mask) = parent_closure_borrows.get(&parent_cv)
                    && mask != 0
                {
                    preview_closures.insert(cv_idx as u16, mask);
                    continue;
                }
            }
            ClosureSource::ParentLocal(parent_l) => {
                if let Some(&mask) = parent_local_borrows.get(&parent_l)
                    && mask != 0
                {
                    preview_closures.insert(cv_idx as u16, mask);
                    continue;
                }
            }
            _ => {}
        }
        if !known_borrow_names.is_empty()
            && let ClosureVariableName::Constant(c) = cv.name
            && let Some(PrimitiveValue::String(s)) = function
                .constants()
                .get(c as usize)
                .and_then(|v| v.as_primitive())
            && let Some(&mask) = known_borrow_names.get(s)
            && mask != 0
        {
            preview_closures.insert(cv_idx as u16, mask);
        }
    }
    if inline_decl == DeclaredOwnership::TreeBorrow {
        if let Some(fn_name) = function
            .func_name()
            .filter(|n| !n.is_empty())
            .or(inferred_name)
        {
            for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
                if let ClosureVariableName::Constant(c) = cv.name
                    && matches!(
                        function.constants().get(c as usize).and_then(|v| v.as_primitive()),
                        Some(PrimitiveValue::String(s)) if s == fn_name
                    )
                {
                    preview_closures.entry(cv_idx as u16).or_insert(0x01);
                }
            }
        }
        if let Some(fn_local) = metadata.function_name_local {
            preview_locals.entry(fn_local).or_insert(0x01);
        }
    }
    let mut dummy = PerceusPlan {
        declared_ownership: inline_decl,
        ..PerceusPlan::default()
    };
    try_plan_borrowed_params(
        function,
        analysis,
        liveness,
        captured_arguments,
        no_spilled_temps,
        &[],
        &preview_locals,
        &preview_closures,
        &mut dummy,
    );
    let mut mask = dummy.unit_borrow_args;
    if (mask & 1) != 0
        && inline_decl != DeclaredOwnership::TreeBorrow
        && !metadata.ts_return_hint.is_guaranteed_primitive()
        && metadata.ts_return_hint != TsTypeHint::Shared
    {
        let entry_acc_local =
            detect_entry_param0_to_local(function, analysis, liveness, captured_arguments)
                .map(|(_, _, l)| l);
        let same_linear_ret_type = SymType::from_hint(metadata.ts_param_hints[0]).is_some()
            && SymType::from_hint(metadata.ts_return_hint)
                == SymType::from_hint(metadata.ts_param_hints[0]);
        let might_return_linear = code.iter().enumerate().any(|(pc, insn)| {
            if !matches!(insn, Instruction::Return)
                || pc == 0
                || analysis.depth[pc].is_none()
                || analysis.label[pc]
            {
                return false;
            }
            match code[pc - 1] {
                Instruction::DefineField(_)
                | Instruction::CopyDataProperties
                | Instruction::GetArg(0) => true,
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                    entry_acc_local == Some(l)
                }
                Instruction::CallMethod(2 | 3) => (0..pc - 1).rev().take(24).any(|q| {
                    matches!(
                        code[q],
                        Instruction::GetField2(k)
                            if const_string(function, k).is_some_and(|s| {
                                js_str_eq_str(s, "with") || js_str_eq_str(s, "toSpliced")
                            })
                    )
                }),
                Instruction::Call(_) => same_linear_ret_type,
                _ => false,
            }
        });
        if might_return_linear {
            mask &= !1;
        }
    }
    mask
}

/// Detects `GetArg(0); InitializeLocal(acc) | PutLocal(acc)` at function entry
/// with zero other `Arg(0)` accesses in the body.
fn detect_entry_param0_to_local(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_arguments: &[bool],
) -> Option<(usize, usize, u16)> {
    let metadata = function.metadata();
    let code = function.code();
    let is_script_or_module =
        metadata.is_module || (function.func_name().is_none() && metadata.argument_count == 0);
    if is_script_or_module
        || metadata.argument_count == 0
        || captured_arguments.first().copied().unwrap_or(true)
        || code.len() < 3
    {
        return None;
    }
    let mut first_pc = 0usize;
    while first_pc < code.len() {
        match code[first_pc] {
            Instruction::Nop | Instruction::SetLocalUninitialized(_) => first_pc += 1,
            Instruction::PushConst(c)
                if first_pc + 1 < code.len()
                    && matches!(code[first_pc + 1], Instruction::Drop)
                    && is_string_const(function, c) =>
            {
                first_pc += 2;
            }
            _ => break,
        }
    }
    if first_pc + 1 >= code.len()
        || analysis.depth[first_pc] != Some(0)
        || analysis.label[first_pc + 1]
        || !matches!(code[first_pc], Instruction::GetArg(0))
    {
        return None;
    }
    let put_pc = first_pc + 1;
    let local = match code[put_pc] {
        Instruction::InitializeLocal(l)
        | Instruction::PutLocal(l)
        | Instruction::PutLocalCheck(l) => l,
        _ => return None,
    };
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if liveness.is_arg_catch_live(pc, 0) {
            return None;
        }
        if pc != first_pc
            && matches!(
                insn,
                Instruction::GetArg(0) | Instruction::PutArg(0) | Instruction::SetArg(0)
            )
        {
            return None;
        }
        if matches!(
            insn,
            Instruction::PushNewTarget
                | Instruction::Gosub(_)
                | Instruction::InitialYield
                | Instruction::Yield
                | Instruction::YieldStar
                | Instruction::AsyncYieldStar
                | Instruction::Await
        ) {
            return None;
        }
    }
    Some((first_pc, put_pc, local))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_function(
    function: &UnlinkedFunction,
    inferred_name: Option<&JsString>,
    declared_map: &[(String, DeclaredOwnership)],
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
    parent_closure_borrows: &FxHashMap<u16, u8>,
    parent_local_borrows: &FxHashMap<u16, u8>,
) -> PerceusPlan {
    let declared_ownership = resolve_declared_ownership(function, inferred_name, declared_map);
    let mut plan = PerceusPlan {
        declared_ownership,
        ..PerceusPlan::default()
    };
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
        || function
            .func_name()
            .is_some_and(|n| js_str_eq_str(n, "__pui_bundle"))
        || code
            .iter()
            .any(|i| matches!(i, Instruction::Arguments(_) | Instruction::Rest(_)))
    {
        return plan;
    }

    let fusible =
        |pc: usize| pc < code.len() && analysis.depth[pc].is_some() && !analysis.label[pc];

    let ts_schemas = function.ts_schemas();
    let param_types: [Option<SymType>; 8] =
        std::array::from_fn(|i| SymType::from_hint(metadata.ts_param_hints[i]));
    let local_defs = function.local_definitions();
    let local_count = usize::from(metadata.local_count);
    let mut local_types: Vec<Option<SymType>> = (0..local_count)
        .map(|l| {
            local_defs
                .get(l)
                .and_then(|d| SymType::from_hint(d.ts_hint))
        })
        .collect();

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

    let mut max_reuse =
        max_reuse_fields_for_window(temp_base, analysis.max_depth, no_spilled_temps);
    let mut max_spread =
        max_spread_overrides_for_window(temp_base, analysis.max_depth, no_spilled_temps);

    // Track stack PC ranges belonging to planned spread literals so nested
    // Perceus plans don't attach double-lowered metadata inside `@slow` regions.
    let mut spread_ranges: Vec<std::ops::RangeInclusive<usize>> = Vec::new();
    let mut tree_locals: FxHashSet<u16> = FxHashSet::default();
    let mut state_init_obj_local: FxHashMap<usize, u16> = FxHashMap::default();

    // Identify locals/closure-vars in this function bound to known `borrow_args` callees.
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
    for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
        match cv.source {
            ClosureSource::ParentClosure(parent_cv) => {
                if let Some(&mask) = parent_closure_borrows.get(&parent_cv)
                    && mask != 0
                {
                    borrow_callee_closures.insert(cv_idx as u16, mask);
                    continue;
                }
            }
            ClosureSource::ParentLocal(parent_l) => {
                if let Some(&mask) = parent_local_borrows.get(&parent_l)
                    && mask != 0
                {
                    borrow_callee_closures.insert(cv_idx as u16, mask);
                    continue;
                }
            }
            _ => {}
        }
        if !known_borrow_names.is_empty()
            && let ClosureVariableName::Constant(c) = cv.name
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
                    Instruction::PutLocal(l)
                    | Instruction::InitializeLocal(l)
                    | Instruction::PutLocalCheck(l) => {
                        if local_writes.get(usize::from(l)).copied() == Some(1) {
                            borrow_callee_locals.insert(l, mask);
                        }
                    }
                    Instruction::PutVar(cv)
                    | Instruction::PutVarInit(cv)
                    | Instruction::PutVarRef(cv)
                    | Instruction::InitializeVarRef(cv)
                    | Instruction::PutVarRefCheck(cv) => {
                        if var_writes.get(usize::from(cv)).copied() == Some(1) {
                            borrow_callee_closures.insert(cv, mask);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // ---- 1. Check if this function qualifies as `PERCEUS_UNIQUE` reusing Param 0 ----
    let is_script_or_module =
        metadata.is_module || (function.func_name().is_none() && metadata.argument_count == 0);
    if !is_script_or_module
        && declared_ownership != DeclaredOwnership::TreeBorrow
        && metadata.argument_count >= 1
        && !captured_arguments.first().copied().unwrap_or(true)
    {
        try_plan_perceus_unique_param0(
            function,
            analysis,
            liveness,
            captured_locals,
            window_locals,
            no_spilled_temps,
            coalesced_slot_of,
            &local_writes,
            max_reuse,
            max_spread,
            param_types[0],
            &borrow_callee_locals,
            &borrow_callee_closures,
            &mut local_types,
            &mut spread_ranges,
            &mut plan,
        );
    }

    let entry_param0_to_local =
        if !plan.unit_perceus_unique && declared_ownership != DeclaredOwnership::TreeBorrow {
            detect_entry_param0_to_local(function, analysis, liveness, captured_arguments)
        } else {
            None
        };

    // ---- 1b. Check if this function qualifies as `PERCEUS_CTOR` (`this` never escapes) ----
    if !plan.unit_perceus_unique
        && entry_param0_to_local.is_none()
        && !is_script_or_module
        && metadata.constructor_kind == ConstructorKind::Base
        && !metadata.class_private_brand
    {
        try_plan_perceus_ctor(function, analysis, &mut plan);
    }

    // ---- 1c. Plan read-only borrowed formal parameters (`CodeUnit::borrow_args`) ----
    let has_ts_struct_param = (0..usize::from(metadata.argument_count).min(8))
        .any(|i| param_types[i].is_some())
        || declared_ownership == DeclaredOwnership::TreeBorrow;
    let borrow_scan_limit = if has_ts_struct_param {
        MAX_TS_BORROW_SCAN_LEN
    } else {
        MAX_BORROW_SCAN_LEN
    };
    if !is_script_or_module
        && metadata.argument_count >= 1
        && (plan.unit_perceus_unique || code.len() <= borrow_scan_limit)
    {
        let mut seeded_self_cvs: Vec<u16> = Vec::new();
        let mut seeded_self_local: Option<u16> = None;
        if declared_ownership == DeclaredOwnership::TreeBorrow {
            if let Some(fn_name) = function
                .func_name()
                .filter(|n| !n.is_empty())
                .or(inferred_name)
            {
                for (cv_idx, cv) in function.closure_variables().iter().enumerate() {
                    let cv_u16 = cv_idx as u16;
                    if !borrow_callee_closures.contains_key(&cv_u16)
                        && let ClosureVariableName::Constant(c) = cv.name
                        && matches!(
                            function.constants().get(c as usize).and_then(|v| v.as_primitive()),
                            Some(PrimitiveValue::String(s)) if s == fn_name
                        )
                    {
                        borrow_callee_closures.insert(cv_u16, 0x01);
                        seeded_self_cvs.push(cv_u16);
                    }
                }
            }
            if let Some(fn_local) = metadata.function_name_local
                && !borrow_callee_locals.contains_key(&fn_local)
            {
                borrow_callee_locals.insert(fn_local, 0x01);
                seeded_self_local = Some(fn_local);
            }
        }
        try_plan_borrowed_params(
            function,
            analysis,
            liveness,
            captured_arguments,
            no_spilled_temps,
            &spread_ranges,
            &borrow_callee_locals,
            &borrow_callee_closures,
            &mut plan,
        );
        if (plan.unit_borrow_args & 1) == 0 {
            for cv_u16 in seeded_self_cvs {
                borrow_callee_closures.remove(&cv_u16);
            }
            if let Some(fn_local) = seeded_self_local {
                borrow_callee_locals.remove(&fn_local);
            }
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

    let in_spread = |pc: usize, ranges: &[std::ops::RangeInclusive<usize>]| {
        ranges.iter().any(|r| r.contains(&pc))
    };

    // ---- 1d. Unescaped local plain-literal SROA (0B heap allocation) ----
    let mut sroa_claimed_locals: FxHashSet<u16> = FxHashSet::default();
    if !is_script_or_module && no_spilled_temps && metadata.eval_kind == EvalKind::None {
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
            if ((obj_pc + 1)..=last_define_pc)
                .any(|p| analysis.label[p] || matches!(code[p], Instruction::Object))
            {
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
            if next_sroa_reg + fields.len() as u32 + analysis.max_depth + 18
                >= oxide_core::bytecode::WINDOW
            {
                break;
            }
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
        let effective_temp_base = temp_base + plan.sroa_reg_count;
        max_reuse =
            max_reuse_fields_for_window(effective_temp_base, analysis.max_depth, no_spilled_temps);
        max_spread = max_spread_overrides_for_window(
            effective_temp_base,
            analysis.max_depth,
            no_spilled_temps,
        );
    }

    // ---- 2. Plan uncaptured window locals: Candidate A (DropReg) & Candidate C (Loop/Call Reuse) ----
    let mut obj_for_put: FxHashMap<usize, usize> = FxHashMap::default();
    let mut child_obj_for_field: FxHashMap<usize, usize> = FxHashMap::default();
    let mut spread_obj_for_put: FxHashMap<usize, usize> = FxHashMap::default();
    let mut new_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut array_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut concat_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
    let mut template_for_put: FxHashMap<usize, (usize, usize)> = FxHashMap::default();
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

    if let Some((_, _, acc_local)) = entry_param0_to_local {
        if !ts_schemas.is_empty()
            && local_types
                .get(usize::from(acc_local))
                .copied()
                .flatten()
                .is_none()
            && let Some(slot) = local_types.get_mut(usize::from(acc_local))
        {
            *slot = param_types[0];
        }
        add_cand(acc_local);
    }

    let empty_aliases = FxHashMap::default();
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
                            && local_types.get(usize::from(l)).copied().flatten().is_none()
                        {
                            let keys: Vec<u32> = fields.iter().map(|&(_, k)| k).collect();
                            if let Some(sid) = match_ts_schema(function, &keys, None) {
                                local_types[usize::from(l)] = Some(SymType::Struct(sid));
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
                        let cand_schema = local_types
                            .get(usize::from(l))
                            .copied()
                            .flatten()
                            .and_then(SymType::as_struct);
                        let allow_nested = cand_schema
                            .is_some_and(|sid| schema_has_heap_children(ts_schemas, sid));
                        scan_spread_reuse_literal(
                            function,
                            analysis,
                            liveness,
                            pc,
                            max_spread,
                            ReuseCandidate::Local(l),
                            allow_nested,
                            cand_schema,
                            &empty_aliases,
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
            Instruction::ArrayFrom(count) if no_spilled_temps && count <= 64 => {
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
                    let room = (255usize
                        .saturating_sub((temp_base + plan.sroa_reg_count) as usize))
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
            Instruction::CallMethod(argc)
                if no_spilled_temps && (1..=255).contains(&argc) && fusible(pc) =>
            {
                let store_pc = pc + 1;
                if let Some(l) = consuming_target(store_pc)
                    && let Some(base) = depth.checked_sub(2 + u32::from(argc))
                    && let Some(start_pc) = find_expr_start(analysis, pc, base)
                    && matches!(code[start_pc], Instruction::PushConst(c) if is_string_const(function, c))
                    && fusible(start_pc + 1)
                    && matches!(code[start_pc + 1], Instruction::GetField2(m)
                        if const_string(function, m).is_some_and(|s| js_str_eq_str(s, "concat")))
                {
                    template_for_put.insert(store_pc, (pc, start_pc));
                    add_cand(l);
                }
            }
            _ => {}
        }
    }

    if !candidate_locals.is_empty() {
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
            template_for_put: &template_for_put,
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

            let is_entry_acc = entry_param0_to_local.is_some_and(|(_, _, acc)| acc == local);
            if !is_entry_acc
                && try_plan_eager_drop_local(
                    function,
                    analysis,
                    liveness,
                    local,
                    no_spilled_temps,
                    &spread_ranges,
                    &producers,
                    &mut plan,
                )
            {
                tracked_phys_slots.insert(phys_slot);
                continue;
            }

            let local_type = local_types.get(local_idx).copied().flatten();
            let entry_init = entry_param0_to_local.filter(|&(_, _, acc)| acc == local);
            if try_plan_state_reuse_local(
                function,
                analysis,
                liveness,
                local,
                no_spilled_temps,
                max_reuse,
                max_spread,
                local_type,
                entry_init,
                &obj_for_put,
                &array_for_put,
                &spread_obj_for_put,
                &borrow_callee_locals,
                &borrow_callee_closures,
                &mut spread_ranges,
                &mut tree_locals,
                &mut state_init_obj_local,
                &mut plan,
            ) {
                tracked_phys_slots.insert(phys_slot);
            }
        }
    }

    // Compute callee-saved parking register budget for `reuse_literals`, `reuse_spreads`,
    // and `reuse_array_withs` (placed below `Lowerer::temp_base`).
    let mut reuse_park = 0u32;
    for rp in plan.reuse_literals.values() {
        if rp.keys.len() > 2 {
            reuse_park = reuse_park.max(rp.keys.len() as u32);
        }
    }
    for sp in plan.reuse_spreads.values() {
        if !sp.nested.is_empty() {
            let max_inner = sp
                .nested
                .iter()
                .map(|n| match n {
                    NestedFieldUpdate::InlineSpread { inner_keys, .. } => {
                        inner_keys.len().max(1) + 1
                    }
                    NestedFieldUpdate::ArrayWith {
                        elem_update: Some(ArrayElemUpdate::InlineSpread { inner_keys, .. }),
                        ..
                    } => inner_keys.len().max(1) + 4,
                    NestedFieldUpdate::ArrayWith { .. } | NestedFieldUpdate::ArrayOp { .. } => 3,
                    NestedFieldUpdate::LinearCall { .. } => 0,
                })
                .max()
                .unwrap_or(0);
            reuse_park = reuse_park.max((sp.keys.len() + max_inner) as u32);
        } else if sp.keys.len() > 1 {
            reuse_park = reuse_park.max(sp.keys.len() as u32);
        }
    }
    for aw in plan.reuse_array_withs.values() {
        let needed = match &aw.elem_update {
            Some(ArrayElemUpdate::InlineSpread { inner_keys, .. }) => {
                (inner_keys.len().max(1) + 3) as u32
            }
            _ => 2,
        };
        reuse_park = reuse_park.max(needed);
    }
    if !plan.reuse_array_ops.is_empty() {
        reuse_park = reuse_park.max(3);
    }
    plan.reuse_park_reg_count = reuse_park;

    // ---- 3. TypeScript Schema-Aware PackedStruct, Zero-IC Slot Access & Tree Perceus ----
    if !ts_schemas.is_empty()
        || param_types.iter().any(Option::is_some)
        || local_types.iter().any(Option::is_some)
        || declared_ownership != DeclaredOwnership::Inferred
    {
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
            &param_types,
            &mut local_types,
            &spread_ranges,
            &tree_locals,
            &state_init_obj_local,
            &borrow_callee_locals,
            &borrow_callee_closures,
            &mut plan,
        );
    }

    if no_spilled_temps {
        plan_inline_tracked_strings(function, analysis, temp_base, &mut plan);
    }

    plan
}

struct LocalProducers<'a> {
    obj_for_put: &'a FxHashMap<usize, usize>,
    child_obj_for_field: &'a FxHashMap<usize, usize>,
    new_for_put: &'a FxHashMap<usize, (usize, usize)>,
    array_for_put: &'a FxHashMap<usize, (usize, usize)>,
    concat_for_put: &'a FxHashMap<usize, (usize, usize)>,
    template_for_put: &'a FxHashMap<usize, (usize, usize)>,
    borrow_callee_locals: &'a FxHashMap<u16, u8>,
    borrow_callee_closures: &'a FxHashMap<u16, u8>,
}

/// Marks inline string `+` concatenations and untagged template literals (`"".concat(...)`)
/// as `MaybeUnique` (`rc == 1`) when directly consumed by:
/// - a non-retaining / borrow call argument (`CallPerceus` with `DROP_MASK`, freeing the
///   temporary formatted string immediately upon return), or
/// - a tree-mode `PackedStruct` / `ReuseSpreadLit` / `ReuseArrayOp(Push)` slot (giving the
///   container unique ownership so replacing the string on a later step frees it eagerly).
fn plan_inline_tracked_strings(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    temp_base: u32,
    plan: &mut PerceusPlan,
) {
    if !function
        .constants()
        .iter()
        .any(|c| matches!(c.as_primitive(), Some(PrimitiveValue::String(_))))
    {
        return;
    }
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];

    let mut tree_field_sinks: FxHashSet<usize> = FxHashSet::default();
    for pl in plan.packed_literals.values() {
        if pl.tracked_mode == 2 {
            for &f_pc in &pl.field_pcs {
                tree_field_sinks.insert(f_pc);
            }
        }
    }
    for sp in plan.reuse_spreads.values() {
        let has_mid_slow = sp.nested.iter().any(|n| {
            matches!(
                n,
                NestedFieldUpdate::ArrayWith {
                    elem_update: Some(ArrayElemUpdate::InlineSpread { .. }),
                    ..
                }
            )
        });
        if sp.tree_mode && !has_mid_slow {
            for (idx, &f_pc) in sp.field_pcs.iter().enumerate() {
                if !sp.nested.iter().any(|n| n.override_idx() == idx) {
                    tree_field_sinks.insert(f_pc);
                }
            }
        }
        for n in &sp.nested {
            if let NestedFieldUpdate::ArrayOp {
                kind: LinearArrayOpKind::Push { val_end_pc, .. },
                ..
            } = n
            {
                tree_field_sinks.insert(*val_end_pc);
            }
        }
    }
    for aop in plan.reuse_array_ops.values() {
        if let LinearArrayOpKind::Push { val_end_pc, .. } = aop.kind {
            tree_field_sinks.insert(val_end_pc);
        }
    }

    if tree_field_sinks.is_empty()
        && !code.iter().any(|i| {
            matches!(
                i,
                Instruction::Call(1..=255) | Instruction::CallMethod(1..=255)
            )
        })
    {
        return;
    }

    let try_attach_unique_str_consumer = |end_expr_pc: usize, plan: &mut PerceusPlan| -> bool {
        if analysis.regions[end_expr_pc] != super::analysis::NO_REGION {
            return false;
        }
        let Some((cons_pc, rel)) = find_stack_consumer(code, analysis, end_expr_pc) else {
            return false;
        };
        if ((end_expr_pc + 1)..=cons_pc)
            .any(|q| analysis.label[q] || analysis.regions[q] != super::analysis::NO_REGION)
            || range_has_materialize(code, analysis, end_expr_pc + 1, cons_pc)
        {
            return false;
        }
        if rel == 1 && tree_field_sinks.contains(&cons_pc) {
            return true;
        }
        match code[cons_pc] {
            Instruction::Call(argc)
                if (1..=255).contains(&argc)
                    && rel >= 1
                    && rel <= u32::from(argc)
                    && (u32::from(argc) - rel) < 8 =>
            {
                let arg_k = (u32::from(argc) - rel) as u8;
                if plan
                    .perceus_calls
                    .get(&cons_pc)
                    .is_some_and(|s| s.linear_arg0.is_some())
                {
                    return false;
                }
                if can_merge_borrow_call(plan, cons_pc, arg_k, PerceusSource::PreMaterialized) {
                    merge_borrow_call(plan, cons_pc, arg_k, PerceusSource::PreMaterialized);
                    plan.perceus_calls
                        .entry(cons_pc)
                        .or_default()
                        .drop_temp_mask |= 1u8 << arg_k;
                    return true;
                }
                false
            }
            Instruction::CallMethod(argc)
                if (1..=255).contains(&argc)
                    && rel >= 1
                    && rel <= u32::from(argc)
                    && (u32::from(argc) - rel) < 8 =>
            {
                let arg_k = (u32::from(argc) - rel) as u8;
                if can_merge_method_borrow_call(plan, cons_pc, arg_k) {
                    merge_method_borrow_call(plan, cons_pc, arg_k, PerceusSource::PreMaterialized);
                    plan.perceus_method_calls
                        .entry(cons_pc)
                        .or_default()
                        .drop_temp_mask |= 1u8 << arg_k;
                    return true;
                }
                false
            }
            _ => false,
        }
    };

    let mut skip_add_until = 0usize;
    for (pc, insn) in code.iter().enumerate() {
        let Some(depth) = analysis.depth[pc] else {
            continue;
        };
        match *insn {
            Instruction::Add if pc >= skip_add_until && fusible(pc) => {
                let right_is_str = pc >= 1
                    && matches!(code[pc - 1], Instruction::PushConst(c) if is_string_const(function, c));
                let mut cached_start_pc: Option<Option<usize>> = None;
                let left_is_str = !right_is_str
                    && {
                        let sp_opt = depth
                            .checked_sub(2)
                            .and_then(|b| find_expr_start(analysis, pc, b));
                        cached_start_pc = Some(sp_opt);
                        sp_opt.is_some_and(|sp_pc| {
                        sp_pc + 1 < pc
                            && matches!(code[sp_pc], Instruction::PushConst(c) if is_string_const(function, c))
                            && !((sp_pc + 1)..=pc).any(|q| analysis.label[q])
                            && ((sp_pc + 2)..pc)
                                .all(|q| analysis.depth[q].is_some_and(|d| d >= depth))
                    })
                    };
                if !right_is_str && !left_is_str {
                    continue;
                }
                let room = (255usize.saturating_sub(
                    (temp_base
                        + plan.sroa_reg_count
                        + plan.reuse_park_reg_count
                        + plan.packed_park_reg_count) as usize,
                ))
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
                if plan.tracked_concat_pcs.contains(&pc) {
                    continue;
                }
                // Ensure the string literal isn't inside an internal branch of a ternary or catch region!
                if (pc..=last_add).all(|q| analysis.regions[q] == super::analysis::NO_REGION)
                    && let Some(start_pc) = cached_start_pc.unwrap_or_else(|| {
                        depth
                            .checked_sub(2)
                            .and_then(|b| find_expr_start(analysis, pc, b))
                    })
                    && !((start_pc + 1)..=last_add).any(|q| analysis.label[q])
                    && try_attach_unique_str_consumer(last_add, plan)
                {
                    plan.tracked_concat_pcs.insert(pc);
                }
            }
            Instruction::CallMethod(argc)
                if (1..=255).contains(&argc) && analysis.depth[pc].is_some() =>
            {
                if plan
                    .perceus_method_calls
                    .get(&pc)
                    .is_some_and(|s| s.unique_return)
                {
                    continue;
                }
                let no_arg_suspend = |from: usize, to: usize| {
                    !(from..to).any(|q| {
                        matches!(
                            code[q],
                            Instruction::Catch(_)
                                | Instruction::Gosub(_)
                                | Instruction::Yield
                                | Instruction::YieldStar
                                | Instruction::AsyncYieldStar
                                | Instruction::Await
                        )
                    })
                };
                if let Some(base) = depth.checked_sub(2 + u32::from(argc))
                    && let Some(start_pc) = find_expr_start_across_branches(analysis, pc, base)
                    && matches!(code[start_pc], Instruction::PushConst(c) if is_string_const(function, c))
                    && fusible(start_pc + 1)
                    && matches!(code[start_pc + 1], Instruction::GetField2(m)
                        if const_string(function, m).is_some_and(|s| js_str_eq_str(s, "concat")))
                    && no_arg_suspend(start_pc + 2, pc)
                    && jumps_confined_to(code, analysis, start_pc + 2, pc, true)
                    && try_attach_unique_str_consumer(pc, plan)
                {
                    plan.perceus_method_calls
                        .entry(pc)
                        .or_default()
                        .unique_return = true;
                }
            }
            _ => {}
        }
    }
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

/// Outcome of classifying a property/element read chain rooted at a `tree=true`
/// borrowed or unique receiver (`E13`, `docs/perceus-ui/engine-tree-reads.md`).
#[derive(Clone, Copy, Debug)]
enum TreeReadOutcome {
    /// Already `STATE_SAFE` (`Number`/`Bool`/`.length`), Layer 3.1 inspect-only
    /// (`StrictEq`, `StrictNeq`, `IsUndefinedOrNull`, `TypeOf`, `Not`, `IfTrue`,
    /// `IfFalse`, `Drop`), or Layer 3.4 string concatenation (`Add` / `ConcatN`).
    ZeroEscape,
    /// Layer 3.4 direct argument `arg_idx` (`0..8`) of `Call(argc)` (`is_method = false`)
    /// or `CallMethod(argc)` (`is_method = true`), lowered via `CallPerceus(BORROW_ONLY)`.
    BorrowCall {
        call_pc: usize,
        arg_idx: u8,
        is_method: bool,
        term_pc: usize,
        field_key: Option<u32>,
        may_be_object: bool,
    },
    /// Layer 3.3 single-write sub-local binding `const sub = <chain>;` (`put_pc`),
    /// with fallback `EscapeAfterRead` info if `sub` cannot stay borrowed.
    SubLocal {
        local: u16,
        sub_sym: Option<SymType>,
        fallback_term_pc: usize,
        fallback_key: Option<u32>,
        fallback_may_be_object: bool,
    },
    /// Layer 3.2 value read: schedule `EscapeReg dst` right after `term_pc` instead
    /// of disqualifying the enclosing function from `tree=true`.
    EscapeAfterRead {
        term_pc: usize,
        field_key: Option<u32>,
        may_be_object: bool,
    },
}

#[derive(Clone, Debug)]
struct TreeReadChainPlan {
    clear_drops: Vec<usize>,
    outcome: TreeReadOutcome,
}

/// Resolves `(is_guaranteed_safe_scalar, is_non_object_prim, is_shared_island, next_sym)`
/// for `Instruction::GetField(fk)` on `cur_sym` across typed, nullable, union, and
/// untyped (`Any`) receivers (`E13` Layer 3.3, `D18` `Shared<T>`).
fn resolve_tree_field_step(
    function: &UnlinkedFunction,
    cur_sym: Option<SymType>,
    fk: u32,
) -> (bool, bool, bool, Option<SymType>) {
    let schemas = function.ts_schemas();
    if matches!(
        cur_sym,
        Some(SymType::StructArray(_) | SymType::PrimitiveArray | SymType::Array)
    ) && const_string(function, fk).is_some_and(|s| js_str_eq_str(s, "length"))
    {
        return (true, true, false, None);
    }
    if let Some(sid) = cur_sym.and_then(SymType::as_struct_or_nullable) {
        if let Some((_, fty)) = schema_field_slot(schemas, sid, function, fk) {
            let safe_scalar = fty.is_primitive() && matches!(cur_sym, Some(SymType::Struct(_)));
            return (
                safe_scalar,
                fty.is_non_object_primitive(),
                matches!(fty, TsFieldType::Shared),
                SymType::from_field_type(fty),
            );
        }
        return (false, false, false, None);
    }
    // Union or untyped (`Any`, e.g. `T | null` or discriminated union in TS):
    // inspect all candidate schemas that declare `fk`.
    let mut matched_any = false;
    let mut all_non_obj_prim = true;
    let mut all_shared_or_prim = true;
    let mut saw_shared = false;
    let mut common_next: Option<Option<SymType>> = None;
    let mut check_sid = |cand_sid: u16| {
        if let Some((_, fty)) = schema_field_slot(schemas, cand_sid, function, fk) {
            matched_any = true;
            if !fty.is_non_object_primitive() {
                all_non_obj_prim = false;
                if matches!(fty, TsFieldType::Shared) {
                    saw_shared = true;
                } else {
                    all_shared_or_prim = false;
                }
            }
            let ns = SymType::from_field_type(fty);
            match common_next {
                None => common_next = Some(ns),
                Some(prev) if prev != ns => common_next = Some(None),
                Some(_) => {}
            }
        }
    };
    if let Some(SymType::StructUnion { ids, len }) = cur_sym {
        for &sid in &ids[..usize::from(len).min(ids.len())] {
            check_sid(sid);
        }
    } else {
        for idx in 0..schemas.len() {
            check_sid(idx as u16);
        }
    }
    if matched_any {
        (
            false,
            all_non_obj_prim,
            saw_shared && all_shared_or_prim,
            common_next.flatten(),
        )
    } else {
        (false, false, false, None)
    }
}

/// Matches straight-line `const sub = <chain>;` (`fusible(step_pc + 1)`) or branched/ternary
/// `const sub = cond ? <chain1> : <chain2>;` (or `cond ? <chain> : null`) landing on a single
/// `InitializeLocal(sub)` / `PutLocal(sub)` join where no incoming branch can push a
/// `STATE_UNIQUE*` allocation (`validate.rs` `join_state` invariant).
fn match_sub_local_init_target(
    code: &[Instruction],
    analysis: &Analysis,
    step_pc: usize,
    no_spilled_temps: bool,
) -> Option<u16> {
    let len = code.len();
    let fusible = |at: usize| at < len && analysis.depth[at].is_some() && !analysis.label[at];
    if fusible(step_pc + 1)
        && let Instruction::InitializeLocal(sub) | Instruction::PutLocal(sub) = code[step_pc + 1]
    {
        return Some(sub);
    }
    if !no_spilled_temps || step_pc + 1 >= len || analysis.depth[step_pc + 1].is_none() {
        return None;
    }
    let expected_depth = analysis.depth[step_pc + 1]?;
    let join_pc = if analysis.label[step_pc + 1] {
        step_pc + 1
    } else if let Instruction::Goto(t1) = code[step_pc + 1] {
        let mut cur = t1 as usize;
        if cur <= step_pc + 1 || cur >= len || analysis.depth[cur] != Some(expected_depth) {
            return None;
        }
        if let Instruction::Goto(t2) = code[cur] {
            let next = t2 as usize;
            if next <= cur || next >= len || analysis.depth[next] != Some(expected_depth) {
                return None;
            }
            cur = next;
        }
        cur
    } else {
        return None;
    };
    let (Instruction::InitializeLocal(sub) | Instruction::PutLocal(sub)) = code[join_pc] else {
        return None;
    };
    let is_uncond_term = |insn: &Instruction| {
        matches!(
            *insn,
            Instruction::Goto(_)
                | Instruction::Return
                | Instruction::ReturnDerived(_)
                | Instruction::Throw
                | Instruction::ThrowDeleteSuper
                | Instruction::ThrowReadOnly(_)
                | Instruction::ThrowRedeclaration(_)
                | Instruction::ThrowIteratorMissingThrow
                | Instruction::Ret
        )
    };
    let is_safe_or_borrow_producer = |insn: &Instruction| {
        matches!(
            *insn,
            Instruction::GetField(_)
                | Instruction::GetArrayEl
                | Instruction::Null
                | Instruction::Undefined
                | Instruction::PushTrue
                | Instruction::PushFalse
                | Instruction::PushI32(_)
                | Instruction::PushConst(_)
        )
    };
    if join_pc > 0
        && analysis.depth[join_pc - 1].is_some()
        && !is_uncond_term(&code[join_pc - 1])
        && !is_safe_or_borrow_producer(&code[join_pc - 1])
    {
        return None;
    }
    for (p, insn) in code.iter().enumerate() {
        if analysis.depth[p].is_none() {
            continue;
        }
        let jumps_here = match *insn {
            Instruction::Goto(t)
            | Instruction::IfTrue(t)
            | Instruction::IfFalse(t)
            | Instruction::Catch(t)
            | Instruction::Gosub(t) => (t as usize) == join_pc,
            _ => false,
        };
        if !jumps_here {
            continue;
        }
        if !matches!(*insn, Instruction::Goto(_))
            || p >= join_pc
            || p == 0
            || analysis.depth[p] != Some(expected_depth)
        {
            return None;
        }
        if !analysis.label[p] {
            if analysis.depth[p - 1].is_none() || !is_safe_or_borrow_producer(&code[p - 1]) {
                return None;
            }
        } else {
            if analysis.depth[p - 1].is_some()
                && !is_uncond_term(&code[p - 1])
                && !is_safe_or_borrow_producer(&code[p - 1])
            {
                return None;
            }
            for (q, q_insn) in code.iter().enumerate() {
                if analysis.depth[q].is_none() {
                    continue;
                }
                let jumps_to_relay = match *q_insn {
                    Instruction::Goto(t)
                    | Instruction::IfTrue(t)
                    | Instruction::IfFalse(t)
                    | Instruction::Catch(t)
                    | Instruction::Gosub(t) => (t as usize) == p,
                    _ => false,
                };
                if jumps_to_relay
                    && (!matches!(*q_insn, Instruction::Goto(_))
                        || q >= p
                        || q == 0
                        || analysis.label[q]
                        || analysis.depth[q] != Some(expected_depth)
                        || analysis.depth[q - 1].is_none()
                        || !is_safe_or_borrow_producer(&code[q - 1]))
                {
                    return None;
                }
            }
        }
    }
    Some(sub)
}

/// Walks a property/element read chain starting at `start_use_pc` (`GetField` or
/// `GetArrayEl`) on a tree-borrowed or tree-unique receiver (`E13` Layers 3.1–3.4).
#[allow(clippy::too_many_arguments)]
fn plan_tree_read_chain(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    recv_sym: Option<SymType>,
    start_use_pc: usize,
    no_spilled_temps: bool,
    allow_sub_local_init: bool,
    borrow_callee_locals: &FxHashMap<u16, u8>,
    borrow_callee_closures: &FxHashMap<u16, u8>,
) -> TreeReadChainPlan {
    let code = function.code();
    let len = code.len();
    let fusible = |at: usize| at < len && analysis.depth[at].is_some() && !analysis.label[at];
    let mut clear_drops = Vec::new();
    let mut cur_sym = recv_sym;
    let mut cur_is_non_obj_prim = false;
    let mut step_pc = start_use_pc;

    for _ in 0..16 {
        let (safe_scalar, is_non_obj_prim, is_shared_island, next_sym, field_key) =
            match code[step_pc] {
                Instruction::GetField(fk) => {
                    if cur_is_non_obj_prim {
                        let is_len =
                            const_string(function, fk).is_some_and(|s| js_str_eq_str(s, "length"));
                        (false, is_len, false, None, Some(fk))
                    } else {
                        let (s, nop, shared, ns) = resolve_tree_field_step(function, cur_sym, fk);
                        (s, nop, shared, ns, Some(fk))
                    }
                }
                Instruction::GetArrayEl => {
                    if cur_is_non_obj_prim {
                        (false, true, false, None, None)
                    } else {
                        let ns = match cur_sym {
                            Some(SymType::StructArray(esid)) => Some(SymType::Struct(esid)),
                            _ => None,
                        };
                        let elem_is_prim = matches!(cur_sym, Some(SymType::PrimitiveArray));
                        (false, elem_is_prim, false, ns, None)
                    }
                }
                _ => {
                    return TreeReadChainPlan {
                        clear_drops,
                        outcome: TreeReadOutcome::ZeroEscape,
                    };
                }
            };

        if safe_scalar && !analysis.label[step_pc] {
            return TreeReadChainPlan {
                clear_drops,
                outcome: TreeReadOutcome::ZeroEscape,
            };
        }

        // `D18` `Shared<T>` island: the slot value is already permanently shared (`rc == 255`).
        // Unless directly inspected/dropped right here, transition the read register to
        // `STATE_SAFE` immediately via `EscapeReg` with `may_be_object: false` (`0` `SubtreeEscape`),
        // so arbitrary downstream JS (`.map()`, `JSON.stringify`, closures, `.plain.ts`) runs freely
        // while keeping the parent's `tree=true` grant intact.
        if is_shared_island {
            if fusible(step_pc + 1) {
                match code[step_pc + 1] {
                    Instruction::IsUndefinedOrNull
                    | Instruction::TypeOf
                    | Instruction::Not
                    | Instruction::IfTrue(_)
                    | Instruction::IfFalse(_) => {
                        return TreeReadChainPlan {
                            clear_drops,
                            outcome: TreeReadOutcome::ZeroEscape,
                        };
                    }
                    Instruction::Drop => {
                        clear_drops.push(step_pc + 1);
                        return TreeReadChainPlan {
                            clear_drops,
                            outcome: TreeReadOutcome::ZeroEscape,
                        };
                    }
                    _ => {}
                }
            }
            return TreeReadChainPlan {
                clear_drops,
                outcome: TreeReadOutcome::EscapeAfterRead {
                    term_pc: step_pc,
                    field_key,
                    may_be_object: false,
                },
            };
        }

        // Layer 3.3 navigation: `.nextField`
        if fusible(step_pc + 1) && matches!(code[step_pc + 1], Instruction::GetField(_)) {
            cur_sym = next_sym;
            cur_is_non_obj_prim = is_non_obj_prim;
            step_pc += 1;
            continue;
        }

        // Layer 3.3 optional-chain navigation: `?.nextField`
        // (`Dup; IsUndefinedOrNull; IfFalse(target); Drop; Undefined; Nop*; Goto(opt_end); GetField`)
        if step_pc + 6 < len
            && fusible(step_pc + 1)
            && matches!(code[step_pc + 1], Instruction::Dup)
            && fusible(step_pc + 2)
            && matches!(code[step_pc + 2], Instruction::IsUndefinedOrNull)
            && fusible(step_pc + 3)
            && let Instruction::IfFalse(t) = code[step_pc + 3]
            && let target = t as usize
            && target >= step_pc + 7
            && target <= step_pc + 10
            && target < len
            && matches!(code[step_pc + 4], Instruction::Drop)
            && matches!(code[step_pc + 5], Instruction::Undefined)
            && ((step_pc + 6)..(target - 1)).all(|q| matches!(code[q], Instruction::Nop))
            && matches!(code[target - 1], Instruction::Goto(_))
            && matches!(code[target], Instruction::GetField(_))
        {
            clear_drops.push(step_pc + 4);
            cur_sym = next_sym;
            cur_is_non_obj_prim = is_non_obj_prim;
            step_pc = target;
            continue;
        }

        // Layer 3.3 navigation: `[idx]`
        if let Some((el_pc, 2)) = find_stack_consumer(code, analysis, step_pc)
            && matches!(code[el_pc], Instruction::GetArrayEl)
            && !range_has_materialize(code, analysis, step_pc + 1, el_pc)
            && !((step_pc + 1)..=el_pc).any(|q| analysis.label[q])
        {
            cur_sym = next_sym;
            cur_is_non_obj_prim = is_non_obj_prim;
            step_pc = el_pc;
            continue;
        }

        // Layer 3.3 single-write borrowed sub-local: `const sub = <chain>;`
        // (including ternary/branched initializers `const sub = cond ? c1 : c2;`)
        if allow_sub_local_init
            && let Some(sub) =
                match_sub_local_init_target(code, analysis, step_pc, no_spilled_temps)
        {
            return TreeReadChainPlan {
                clear_drops,
                outcome: TreeReadOutcome::SubLocal {
                    local: sub,
                    sub_sym: next_sym,
                    fallback_term_pc: step_pc,
                    fallback_key: field_key,
                    fallback_may_be_object: !is_non_obj_prim,
                },
            };
        }

        // Terminal read `step_pc`: check consumer for Layer 3.1 or Layer 3.4.
        // Internal self-contained branches (e.g. `?.`, `?:`, `&&`, `||` in sibling
        // expression arguments between `start_use_pc` and `cons_pc`) are safe as long
        // as no suspension/try/gosub occurs and all jumps stay confined to
        // `(start_use_pc + 1)..=cons_pc`.
        let range_suspends = |from: usize, to: usize| {
            (from..to).any(|q| {
                matches!(
                    code[q],
                    Instruction::Catch(_)
                        | Instruction::Gosub(_)
                        | Instruction::Yield
                        | Instruction::YieldStar
                        | Instruction::AsyncYieldStar
                        | Instruction::Await
                )
            })
        };
        if let Some((cons_pc, rel)) = find_stack_consumer_across_branches(code, analysis, step_pc)
            && !range_suspends(start_use_pc + 1, cons_pc)
            && jumps_confined_to(code, analysis, start_use_pc + 1, cons_pc, true)
        {
            match (&code[cons_pc], rel) {
                // Layer 3.1: inspect-only consumers (`0` `EscapeReg`)
                (
                    Instruction::IsUndefinedOrNull
                    | Instruction::TypeOf
                    | Instruction::Not
                    | Instruction::IfTrue(_)
                    | Instruction::IfFalse(_),
                    1,
                )
                | (Instruction::StrictEq | Instruction::StrictNeq, 1 | 2) => {
                    return TreeReadChainPlan {
                        clear_drops,
                        outcome: TreeReadOutcome::ZeroEscape,
                    };
                }
                (Instruction::Drop, 1) => {
                    clear_drops.push(cons_pc);
                    return TreeReadChainPlan {
                        clear_drops,
                        outcome: TreeReadOutcome::ZeroEscape,
                    };
                }
                // Layer 3.4A: string concatenation (`Add` / `ConcatN`)
                (Instruction::Add, 1 | 2) if no_spilled_temps => {
                    return TreeReadChainPlan {
                        clear_drops,
                        outcome: TreeReadOutcome::ZeroEscape,
                    };
                }
                // Layer 3.4B: direct argument `0..8` of `Call(argc)` or `CallMethod(argc)`.
                // Non-object primitives (e.g. `string`) may borrow into non-retaining host
                // functions; object/subtree values (`!is_non_obj_prim`) ONLY borrow into
                // callees statically proven to borrow that argument, otherwise falling back
                // to Layer 3.2 `EscapeAfterRead` (`EscapeReg` + `SubtreeEscape` for `PUI801`).
                (&Instruction::Call(argc), r)
                    if no_spilled_temps
                        && (1..=255).contains(&argc)
                        && r >= 1
                        && r <= u32::from(argc)
                        && (u32::from(argc) - r) < 8 =>
                {
                    let arg_idx = (u32::from(argc) - r) as u8;
                    if is_non_obj_prim
                        || known_callee_borrows_arg(
                            code,
                            analysis,
                            cons_pc,
                            argc,
                            arg_idx,
                            borrow_callee_locals,
                            borrow_callee_closures,
                        )
                    {
                        return TreeReadChainPlan {
                            clear_drops,
                            outcome: TreeReadOutcome::BorrowCall {
                                call_pc: cons_pc,
                                arg_idx,
                                is_method: false,
                                term_pc: step_pc,
                                field_key,
                                may_be_object: !is_non_obj_prim,
                            },
                        };
                    }
                }
                (&Instruction::CallMethod(argc), r)
                    if is_non_obj_prim
                        && no_spilled_temps
                        && (1..=255).contains(&argc)
                        && r >= 1
                        && r <= u32::from(argc)
                        && (u32::from(argc) - r) < 8 =>
                {
                    return TreeReadChainPlan {
                        clear_drops,
                        outcome: TreeReadOutcome::BorrowCall {
                            call_pc: cons_pc,
                            arg_idx: (u32::from(argc) - r) as u8,
                            is_method: true,
                            term_pc: step_pc,
                            field_key,
                            may_be_object: false,
                        },
                    };
                }
                _ => {}
            }
        }

        // Layer 3.2 fallback: emit `EscapeReg` immediately after `step_pc`.
        return TreeReadChainPlan {
            clear_drops,
            outcome: TreeReadOutcome::EscapeAfterRead {
                term_pc: step_pc,
                field_key,
                may_be_object: !is_non_obj_prim,
            },
        };
    }

    TreeReadChainPlan {
        clear_drops,
        outcome: TreeReadOutcome::EscapeAfterRead {
            term_pc: step_pc,
            field_key: None,
            may_be_object: true,
        },
    }
}

/// Checks whether a read consumer at `use_pc` (`GetField` or `GetArrayEl`) on a
/// `SymType` receiver produces `ZeroEscape` with no sub-local or `EscapeReg`.
fn is_tree_safe_sym_read(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    sym: SymType,
    use_pc: usize,
) -> bool {
    let empty = FxHashMap::default();
    let chain = plan_tree_read_chain(
        function,
        analysis,
        Some(sym),
        use_pc,
        true,
        false,
        &empty,
        &empty,
    );
    chain.clear_drops.is_empty() && matches!(chain.outcome, TreeReadOutcome::ZeroEscape)
}

type Param0FieldAliases = (FxHashMap<u16, u32>, FxHashSet<usize>, Vec<(u16, SymType)>);

/// Scans uncaptured single-write window locals `const w = s.field;` on `Param(0)`
/// (`SymType::Struct(sid)`), returning `(alias_map: local -> field_key_const, alias_init_get_pcs, local_types_updates)`.
#[allow(clippy::too_many_arguments)]
fn collect_param0_field_aliases(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_locals: &[bool],
    window_locals: u32,
    coalesced_slot_of: &[u16],
    local_writes: &[u32],
    sid: u16,
) -> Param0FieldAliases {
    let code = function.code();
    let len = code.len();
    let schemas = function.ts_schemas();
    let fusible = |at: usize| at < len && analysis.depth[at].is_some() && !analysis.label[at];
    let mut aliases = FxHashMap::default();
    let mut init_gets = FxHashSet::default();
    let mut typed_locals = Vec::new();

    for pc in 0..len {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(code[pc], Instruction::GetArg(0))
            && fusible(pc + 1)
            && fusible(pc + 2)
            && let Instruction::GetField(fk) = code[pc + 1]
            && let Some((_, fty)) = schema_field_slot(schemas, sid, function, fk)
            && let Instruction::InitializeLocal(al) | Instruction::PutLocal(al) = code[pc + 2]
        {
            let Some(al_sym) = SymType::from_field_type(fty) else {
                continue;
            };
            let al_idx = usize::from(al);
            let put_pc = pc + 2;
            let Some(&phys_slot) = coalesced_slot_of.get(al_idx) else {
                continue;
            };
            let sole_phys_owner = coalesced_slot_of
                .iter()
                .filter(|&&s| s == phys_slot)
                .count()
                == 1;
            let phys_ok = u32::from(phys_slot) < window_locals && sole_phys_owner;
            if captured_locals.get(al_idx).copied().unwrap_or(true)
                || !phys_ok
                || local_writes.get(al_idx).copied() != Some(1)
                || (0..len)
                    .any(|k| analysis.depth[k].is_some() && liveness.is_local_catch_live(k, al))
            {
                continue;
            }
            // Verify every read of `al` is either:
            // - `GetLocal(al); CopyDataProperties` (inner spread `{ ...al, ... }`),
            // - `GetLocal(al); GetField2("with"|"slice"|"toSpliced")` or `[...al, v]`,
            // - inspect-only read on `al` itself (`u !== null`, `!u`, `typeof u`),
            // - tree-safe read (`al.prim`, `al.str === "x"`, `al.length`, `al[i].prim`), or
            // - linear arg0 of an inner helper call inside a spread.
            let mut reads_ok = true;
            for k in 0..len {
                if analysis.depth[k].is_none() {
                    continue;
                }
                if matches!(code[k], Instruction::GetLocal(x) | Instruction::GetLocalCheck(x) if x == al)
                {
                    if k <= put_pc || !fusible(k + 1) {
                        reads_ok = false;
                        break;
                    }
                    if matches!(
                        code[k + 1],
                        Instruction::CopyDataProperties | Instruction::Append
                    ) || matches!(code[k + 1], Instruction::GetField2(m)
                    if const_string(function, m).is_some_and(|s| {
                        js_str_eq_str(s, "with")
                            || js_str_eq_str(s, "slice")
                            || js_str_eq_str(s, "toSpliced")
                    })) {
                        continue;
                    }
                    if is_tree_safe_sym_read(function, analysis, al_sym, k + 1) {
                        continue;
                    }
                    if let Some(NonEscapeUse::Read { use_pc, .. }) = classify_non_escaping_use(
                        code,
                        analysis,
                        k,
                        PerceusSource::Local(al),
                        false,
                        true,
                    ) && (!matches!(
                        code[use_pc],
                        Instruction::GetField(_) | Instruction::GetArrayEl | Instruction::Drop
                    ) || is_tree_safe_sym_read(function, analysis, al_sym, use_pc))
                    {
                        continue;
                    }
                    // Also allow `GetArrayEl` on `al` inside `{ ...al[i] }` or `helper(al[i], ...)` when `al` is `StructArray`
                    if matches!(
                        al_sym,
                        SymType::StructArray(_) | SymType::PrimitiveArray | SymType::Array
                    ) && let Some((el_pc, rel)) = find_stack_consumer(code, analysis, k)
                        && rel == 2
                        && matches!(code[el_pc], Instruction::GetArrayEl)
                        && let Some((cons_pc, cons_rel)) =
                            find_stack_consumer(code, analysis, el_pc)
                        && (matches!(
                            (&code[cons_pc], cons_rel),
                            (Instruction::CopyDataProperties, 1)
                                | (Instruction::PutArrayEl, 1)
                                | (Instruction::CallMethod(2), 1)
                        ) || matches!(&code[cons_pc], Instruction::Call(argc) if (1..=255).contains(argc) && cons_rel == u32::from(*argc)))
                    {
                        continue;
                    }
                    reads_ok = false;
                    break;
                }
            }
            if reads_ok {
                aliases.insert(al, fk);
                init_gets.insert(pc);
                typed_locals.push((al, al_sym));
            }
        }
    }
    (aliases, init_gets, typed_locals)
}

#[allow(clippy::too_many_arguments)]
fn try_plan_perceus_unique_param0(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_locals: &[bool],
    window_locals: u32,
    no_spilled_temps: bool,
    coalesced_slot_of: &[u16],
    local_writes: &[u32],
    max_reuse: usize,
    max_spread: usize,
    param0_type: Option<SymType>,
    borrow_callee_locals: &FxHashMap<u16, u8>,
    borrow_callee_closures: &FxHashMap<u16, u8>,
    local_types: &mut [Option<SymType>],
    spread_ranges: &mut Vec<std::ops::RangeInclusive<usize>>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];
    let ts_schemas = function.ts_schemas();
    let declared_tree_unique = plan.declared_ownership == DeclaredOwnership::TreeUniqueInOut;
    let param0_schema = param0_type.and_then(SymType::as_struct);
    let param0_is_heap_tree =
        declared_tree_unique || param0_type.is_some_and(|ty| ty.is_heap_tree(ts_schemas));
    let allow_nested = param0_is_heap_tree;
    let is_array_param0 = declared_tree_unique
        || matches!(
            param0_type,
            Some(SymType::StructArray(_) | SymType::PrimitiveArray | SymType::Array)
        );

    // Parameter 0 must never be catch-live or live across `Gosub`/`Yield`/`Await`/`NewTarget`.
    let mut has_param0_reassignment = false;
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if liveness.is_arg_catch_live(pc, 0) {
            return false;
        }
        match *insn {
            Instruction::PutArg(0) => has_param0_reassignment = true,
            Instruction::SetArg(0) => {
                if !(fusible(pc + 1) && matches!(code[pc + 1], Instruction::Drop)) {
                    return false;
                }
                has_param0_reassignment = true;
            }
            Instruction::PushNewTarget
            | Instruction::Gosub(_)
            | Instruction::InitialYield
            | Instruction::Yield
            | Instruction::YieldStar
            | Instruction::AsyncYieldStar
            | Instruction::Await => return false,
            _ => {}
        }
    }

    let (field_aliases, alias_init_gets, alias_local_types) =
        if !has_param0_reassignment && let Some(sid) = param0_schema {
            collect_param0_field_aliases(
                function,
                analysis,
                liveness,
                captured_locals,
                window_locals,
                coalesced_slot_of,
                local_writes,
                sid,
            )
        } else {
            (FxHashMap::default(), FxHashSet::default(), Vec::new())
        };

    let mut reuse_lits = Vec::new();
    let mut reuse_spreads = Vec::new();
    let mut reuse_array_withs = Vec::new();
    let mut reuse_array_ops = Vec::new();
    let mut linear_calls: Vec<(usize, Option<usize>)> = Vec::new();
    let mut lit_ranges = Vec::new();
    let mut consumed_get_pcs: FxHashSet<usize> = alias_init_gets.clone();
    let mut has_nested_tree_op = false;

    let is_param0_sink = |after_pc: usize| -> bool {
        if !fusible(after_pc) {
            return false;
        }
        match code[after_pc] {
            Instruction::Return => !liveness.is_arg_live_out(after_pc - 1, 0),
            Instruction::PutArg(0) => true,
            Instruction::SetArg(0) => {
                fusible(after_pc + 1) && matches!(code[after_pc + 1], Instruction::Drop)
            }
            _ => false,
        }
    };

    let mut satisfied_put_arg_pcs: FxHashSet<usize> = FxHashSet::default();
    let allow_linear_tail_return = declared_tree_unique
        || (param0_type.is_some()
            && SymType::from_hint(function.metadata().ts_return_hint) == param0_type);

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        match *insn {
            Instruction::Object => {
                if let Some((field_pcs, keys)) =
                    scan_plain_reuse_literal(function, analysis, pc, max_reuse)
                    && let Some(&last_f) = field_pcs.last()
                    && is_param0_sink(last_f + 1)
                    && param0_schema.is_none_or(|p_sid| {
                        match_ts_schema(function, &keys, Some(p_sid)) == Some(p_sid)
                    })
                    && !(param0_schema.is_none()
                        && matches!(code[last_f + 1], Instruction::Return)
                        && function.metadata().ts_return_hint.as_struct().is_some())
                {
                    if matches!(
                        code[last_f + 1],
                        Instruction::PutArg(0) | Instruction::SetArg(0)
                    ) {
                        satisfied_put_arg_pcs.insert(last_f + 1);
                    }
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
                        liveness,
                        pc,
                        max_spread,
                        ReuseCandidate::Param0,
                        allow_nested,
                        param0_schema,
                        &field_aliases,
                    )
                    && is_param0_sink(sp.last_pc + 1)
                {
                    if matches!(
                        code[sp.last_pc + 1],
                        Instruction::PutArg(0) | Instruction::SetArg(0)
                    ) {
                        satisfied_put_arg_pcs.insert(sp.last_pc + 1);
                    }
                    consumed_get_pcs.insert(pc + 1);
                    for nest in &sp.nested {
                        has_nested_tree_op = true;
                        match nest {
                            NestedFieldUpdate::InlineSpread {
                                inner_obj_pc,
                                alias_local: None,
                                ..
                            } => {
                                consumed_get_pcs.insert(*inner_obj_pc + 1);
                            }
                            NestedFieldUpdate::LinearCall {
                                get_cand_pc,
                                alias_local: None,
                                ..
                            } => {
                                consumed_get_pcs.insert(*get_cand_pc);
                            }
                            NestedFieldUpdate::ArrayWith {
                                get_cand_pc,
                                alias_local: None,
                                elem_update,
                                ..
                            } => {
                                consumed_get_pcs.insert(*get_cand_pc);
                                if let Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) =
                                    elem_update
                                {
                                    consumed_get_pcs.insert(*elem_obj_pc + 1);
                                } else if let Some(ArrayElemUpdate::LinearCall {
                                    elem_get_cand_pc,
                                    ..
                                }) = elem_update
                                {
                                    consumed_get_pcs.insert(*elem_get_cand_pc);
                                }
                            }
                            NestedFieldUpdate::ArrayOp {
                                cand_get_pc,
                                alias_local: None,
                                kind,
                                ..
                            } => {
                                consumed_get_pcs.insert(*cand_get_pc);
                                if let LinearArrayOpKind::Swap {
                                    idx_i_pc, idx_j_pc, ..
                                } = kind
                                {
                                    consumed_get_pcs.insert(*idx_i_pc + 1);
                                    consumed_get_pcs.insert(*idx_j_pc + 5);
                                }
                            }
                            _ => {}
                        }
                    }
                    lit_ranges.push(pc..=sp.last_pc);
                    reuse_spreads.push((pc, sp));
                }
            }
            Instruction::Drop if is_array_param0 && pc >= 6 && is_param0_sink(pc + 1) => {
                if let Some(depth) = analysis.depth[pc]
                    && let Some(arr_base) = depth.checked_sub(2)
                    && let Some(start_pc) = find_expr_start(analysis, pc, arr_base)
                    && !lit_ranges.iter().any(|r| r.contains(&start_pc))
                    && let Some((cand_get_pc, aop)) = scan_reuse_array_op(
                        function,
                        analysis,
                        start_pc,
                        pc,
                        ReuseCandidate::Param0,
                    )
                {
                    if matches!(
                        code[pc + 1],
                        Instruction::PutArg(0) | Instruction::SetArg(0)
                    ) {
                        satisfied_put_arg_pcs.insert(pc + 1);
                    }
                    consumed_get_pcs.insert(cand_get_pc);
                    has_nested_tree_op = true;
                    lit_ranges.push(start_pc..=pc);
                    reuse_array_ops.push((start_pc, aop));
                }
            }
            Instruction::CallMethod(argc @ (2 | 3))
                if is_array_param0 && is_param0_sink(pc + 1) =>
            {
                if let Some(depth) = analysis.depth[pc]
                    && let Some(arr_base) = depth.checked_sub(2 + u32::from(argc))
                    && let Some(cand_get_pc) = find_arg0_at_depth(code, analysis, pc, arr_base)
                    && !lit_ranges.iter().any(|r| r.contains(&cand_get_pc))
                {
                    if let Some((_, aop)) = scan_reuse_array_op(
                        function,
                        analysis,
                        cand_get_pc,
                        pc,
                        ReuseCandidate::Param0,
                    ) {
                        if matches!(
                            code[pc + 1],
                            Instruction::PutArg(0) | Instruction::SetArg(0)
                        ) {
                            satisfied_put_arg_pcs.insert(pc + 1);
                        }
                        consumed_get_pcs.insert(cand_get_pc);
                        if let LinearArrayOpKind::Swap {
                            idx_i_pc, idx_j_pc, ..
                        } = aop.kind
                        {
                            consumed_get_pcs.insert(idx_i_pc + 1);
                            consumed_get_pcs.insert(idx_j_pc + 5);
                        }
                        has_nested_tree_op = true;
                        lit_ranges.push(cand_get_pc..=pc);
                        reuse_array_ops.push((cand_get_pc, aop));
                    } else if argc == 2
                        && let Some(aw) = scan_reuse_array_with(
                            function,
                            analysis,
                            cand_get_pc,
                            pc,
                            ReuseCandidate::Param0,
                        )
                    {
                        if matches!(
                            code[pc + 1],
                            Instruction::PutArg(0) | Instruction::SetArg(0)
                        ) {
                            satisfied_put_arg_pcs.insert(pc + 1);
                        }
                        consumed_get_pcs.insert(cand_get_pc);
                        match &aw.elem_update {
                            Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) => {
                                consumed_get_pcs.insert(*elem_obj_pc + 1);
                            }
                            Some(ArrayElemUpdate::LinearCall {
                                elem_get_cand_pc, ..
                            }) => {
                                consumed_get_pcs.insert(*elem_get_cand_pc);
                            }
                            None => {}
                        }
                        has_nested_tree_op = true;
                        lit_ranges.push(cand_get_pc..=pc);
                        reuse_array_withs.push((cand_get_pc, aw));
                    }
                }
            }
            Instruction::PutArg(0) | Instruction::SetArg(0)
                if !satisfied_put_arg_pcs.contains(&pc) =>
            {
                if no_spilled_temps
                    && pc >= 3
                    && fusible(pc)
                    && let Instruction::Call(argc) = code[pc - 1]
                    && (1..=255).contains(&argc)
                {
                    let call_pc = pc - 1;
                    if !lit_ranges.iter().any(|r| r.contains(&call_pc))
                        && can_merge_linear_call(plan, call_pc, PerceusSource::Param(0))
                        && let Some((get_s_pc, needs_eager)) = find_perceus_call_arg0_source(
                            code,
                            analysis,
                            call_pc,
                            argc,
                            PerceusSource::Param(0),
                        )
                        && !((get_s_pc + 1)..pc)
                            .any(|k| insn_writes_source(&code[k], PerceusSource::Param(0)))
                    {
                        satisfied_put_arg_pcs.insert(pc);
                        consumed_get_pcs.insert(get_s_pc);
                        linear_calls.push((call_pc, needs_eager.then_some(get_s_pc)));
                    } else {
                        return false;
                    }
                } else {
                    return false;
                }
            }
            Instruction::Return
                if allow_linear_tail_return
                    && no_spilled_temps
                    && pc >= 3
                    && is_param0_sink(pc) =>
            {
                if let Instruction::Call(argc) = code[pc - 1]
                    && (1..=255).contains(&argc)
                {
                    let call_pc = pc - 1;
                    if !lit_ranges.iter().any(|r| r.contains(&call_pc))
                        && !known_callee_borrows_arg(
                            code,
                            analysis,
                            call_pc,
                            argc,
                            0,
                            borrow_callee_locals,
                            borrow_callee_closures,
                        )
                        && can_merge_linear_call(plan, call_pc, PerceusSource::Param(0))
                        && let Some((get_s_pc, needs_eager)) = find_perceus_call_arg0_source(
                            code,
                            analysis,
                            call_pc,
                            argc,
                            PerceusSource::Param(0),
                        )
                        && !((get_s_pc + 1)..pc)
                            .any(|k| insn_writes_source(&code[k], PerceusSource::Param(0)))
                    {
                        consumed_get_pcs.insert(get_s_pc);
                        linear_calls.push((call_pc, needs_eager.then_some(get_s_pc)));
                    }
                }
            }
            _ => {}
        }
    }

    let has_identity_return = (0..len).any(|pc| {
        analysis.depth[pc].is_some()
            && matches!(code[pc], Instruction::GetArg(0))
            && !consumed_get_pcs.contains(&pc)
            && fusible(pc + 1)
            && matches!(code[pc + 1], Instruction::Return)
    });

    if reuse_lits.is_empty()
        && reuse_spreads.is_empty()
        && reuse_array_withs.is_empty()
        && reuse_array_ops.is_empty()
        && linear_calls.is_empty()
        && !(declared_tree_unique && has_identity_return)
    {
        return false;
    }

    // Verify all alias locals are dead-after every mutating reuse site!
    if !field_aliases.is_empty() {
        for &al in field_aliases.keys() {
            let conflict = reuse_lits.iter().any(|(_, rp)| {
                rp.field_pcs
                    .last()
                    .is_some_and(|&f| liveness.is_local_live_out(f, al))
            }) || reuse_spreads
                .iter()
                .any(|(_, sp)| liveness.is_local_live_out(sp.last_pc, al))
                || reuse_array_withs
                    .iter()
                    .any(|(_, aw)| liveness.is_local_live_out(aw.call_pc, al))
                || reuse_array_ops
                    .iter()
                    .any(|(_, aop)| liveness.is_local_live_out(aop.end_pc(), al))
                || linear_calls
                    .iter()
                    .any(|&(c_pc, _)| liveness.is_local_live_out(c_pc, al));
            if conflict {
                return false;
            }
        }
    }

    // E14: Plan in tree mode (`TREE_PARAM0`) whenever parameter 0's type has heap
    // children (nested structs, arrays, unique strings, nullable/unions) or is
    // declared `TreeUniqueInOut`, even for shallow scalar/string/null updates!
    let needs_tree_param0 = has_nested_tree_op
        || !field_aliases.is_empty()
        || param0_is_heap_tree
        || declared_tree_unique;

    let mut saw_object_read = !reuse_spreads.is_empty()
        || !reuse_array_withs.is_empty()
        || !reuse_array_ops.is_empty()
        || !linear_calls.is_empty()
        || !field_aliases.is_empty()
        || (declared_tree_unique && has_identity_return);
    let mut escape_gets = FxHashSet::default();
    let mut clear_drops = Vec::new();
    let mut borrow_gotos = Vec::new();
    let mut borrow_calls: Vec<(usize, u8, PerceusSource, Option<usize>)> = Vec::new();
    let mut method_borrow_calls: Vec<(usize, u8, PerceusSource)> = Vec::new();
    let mut escape_after_reads: Vec<(usize, Option<u32>, bool)> = Vec::new();
    let mut tx_borrowed_subs: Vec<u16> = Vec::new();
    let mut tx_accepted_subs: Vec<(u16, Option<SymType>)> = Vec::new();
    let mut tx_rejected_subs: Vec<u16> = Vec::new();
    let mut tx_borrowed_local_types: Vec<(u16, SymType)> = Vec::new();
    let mut packed_write_pcs: Vec<(usize, usize)> = Vec::new();
    let mut tree_reads_ok = true;

    let param0_packed_sid = param0_type.and_then(SymType::as_struct_or_nullable);
    let mut saw_tree_get_before_pc = false;

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::GetArg(0)) {
            if consumed_get_pcs.contains(&pc) {
                continue;
            }
            if fusible(pc + 1) && matches!(code[pc + 1], Instruction::Return) {
                if has_param0_reassignment && liveness.is_arg_live_out(pc, 0) {
                    return false;
                }
                continue;
            }
            let in_reuse_lit = lit_ranges.iter().any(|r| r.contains(&pc));
            if let Some(use_kind) = classify_non_escaping_use(
                code,
                analysis,
                pc,
                PerceusSource::Param(0),
                param0_packed_sid.is_some(),
                true,
            ) {
                match use_kind {
                    NonEscapeUse::Read { use_pc, .. } => {
                        if let Instruction::PutField(key_const) = code[use_pc] {
                            let valid_packed_write = param0_packed_sid
                                .and_then(|sid| {
                                    schema_field_slot(ts_schemas, sid, function, key_const)
                                })
                                .is_some_and(|(_, fty)| {
                                    matches!(
                                        fty,
                                        TsFieldType::Number
                                            | TsFieldType::Bool
                                            | TsFieldType::Primitive
                                            | TsFieldType::Shared
                                    )
                                })
                                && field_aliases.is_empty()
                                && !saw_tree_get_before_pc
                                && ((pc + 1)..use_pc).all(|q| {
                                    !analysis.label[q]
                                        && matches!(code[q], Instruction::GetArg(a) if a > 0)
                                });
                            if valid_packed_write {
                                saw_object_read = true;
                                packed_write_pcs.push((pc, use_pc));
                                continue;
                            }
                            if in_reuse_lit
                                || (has_param0_reassignment && liveness.is_arg_live_out(pc, 0))
                            {
                                return false;
                            }
                            escape_gets.insert(pc);
                            continue;
                        }
                        if matches!(
                            code[use_pc],
                            Instruction::GetField(_) | Instruction::GetArrayEl
                        ) {
                            saw_tree_get_before_pc = true;
                            saw_object_read = true;
                            if needs_tree_param0 {
                                let chain = plan_tree_read_chain(
                                    function,
                                    analysis,
                                    param0_type,
                                    use_pc,
                                    no_spilled_temps,
                                    true,
                                    borrow_callee_locals,
                                    borrow_callee_closures,
                                );
                                clear_drops.extend(chain.clear_drops);
                                match chain.outcome {
                                    TreeReadOutcome::ZeroEscape => {}
                                    TreeReadOutcome::BorrowCall {
                                        call_pc,
                                        arg_idx,
                                        is_method,
                                        term_pc,
                                        field_key,
                                        may_be_object,
                                    } => {
                                        if !is_method
                                            && linear_calls.iter().all(|&(c, _)| c != call_pc)
                                            && can_merge_borrow_call(
                                                plan,
                                                call_pc,
                                                arg_idx,
                                                PerceusSource::PreMaterialized,
                                            )
                                            && !borrow_calls
                                                .iter()
                                                .any(|&(c, k, _, _)| c == call_pc && k == arg_idx)
                                        {
                                            borrow_calls.push((
                                                call_pc,
                                                arg_idx,
                                                PerceusSource::PreMaterialized,
                                                None,
                                            ));
                                        } else if is_method
                                            && can_merge_method_borrow_call(plan, call_pc, arg_idx)
                                            && !method_borrow_calls
                                                .iter()
                                                .any(|&(c, k, _)| c == call_pc && k == arg_idx)
                                        {
                                            method_borrow_calls.push((
                                                call_pc,
                                                arg_idx,
                                                PerceusSource::PreMaterialized,
                                            ));
                                        } else {
                                            escape_after_reads.push((
                                                term_pc,
                                                field_key,
                                                may_be_object,
                                            ));
                                        }
                                    }
                                    TreeReadOutcome::SubLocal {
                                        local: sub,
                                        sub_sym,
                                        fallback_term_pc,
                                        fallback_key,
                                        fallback_may_be_object,
                                    } => {
                                        let existing_calls_3: Vec<(usize, u8, PerceusSource)> =
                                            borrow_calls
                                                .iter()
                                                .map(|&(c, k, s, _)| (c, k, s))
                                                .collect();
                                        let is_sole_phys = |sl: u16| -> bool {
                                            coalesced_slot_of.get(usize::from(sl)).is_some_and(
                                                |&ps| {
                                                    coalesced_slot_of
                                                        .iter()
                                                        .filter(|&&s| s == ps)
                                                        .count()
                                                        == 1
                                                },
                                            )
                                        };
                                        let live_in_range =
                                            |sl: u16, start_q: usize, end_q: usize| -> bool {
                                                (start_q..=end_q).any(|q| {
                                                    liveness.is_local_live_in(q, sl)
                                                        || liveness.is_local_live_out(q, sl)
                                                })
                                            };
                                        let disjoint_from_mutations = |sl: u16| -> bool {
                                            !reuse_lits.iter().any(|(obj_pc, rp)| {
                                                let end_pc =
                                                    rp.field_pcs.last().copied().unwrap_or(*obj_pc);
                                                live_in_range(sl, *obj_pc, end_pc)
                                            }) && !reuse_spreads.iter().any(|(obj_pc, sp)| {
                                                live_in_range(sl, *obj_pc, sp.last_pc)
                                            }) && !reuse_array_withs.iter().any(|(cg_pc, aw)| {
                                                live_in_range(sl, *cg_pc, aw.call_pc)
                                            }) && !reuse_array_ops.iter().any(|(st_pc, aop)| {
                                                live_in_range(sl, *st_pc, aop.end_pc())
                                            }) && !linear_calls.iter().any(|&(c_pc, e_pc)| {
                                                live_in_range(sl, e_pc.unwrap_or(c_pc), c_pc)
                                            })
                                        };
                                        if !in_reuse_lit
                                            && let Some(pos) =
                                                tx_accepted_subs.iter().position(|&(s, _)| s == sub)
                                        {
                                            if tx_accepted_subs[pos].1 != sub_sym {
                                                tx_accepted_subs[pos].1 = None;
                                                tx_borrowed_local_types.retain(|&(s, _)| s != sub);
                                                if verify_borrowed_sub_local(
                                                    function,
                                                    analysis,
                                                    liveness,
                                                    captured_locals,
                                                    window_locals,
                                                    no_spilled_temps,
                                                    coalesced_slot_of,
                                                    local_writes,
                                                    borrow_callee_locals,
                                                    borrow_callee_closures,
                                                    plan,
                                                    &[],
                                                    &[],
                                                    sub,
                                                    None,
                                                    true,
                                                    2,
                                                )
                                                .is_none()
                                                {
                                                    return false;
                                                }
                                            }
                                        } else if !in_reuse_lit
                                            && !tx_rejected_subs.contains(&sub)
                                            && local_writes.get(usize::from(sub)).copied()
                                                == Some(1)
                                            && let Some(res) = verify_borrowed_sub_local(
                                                function,
                                                analysis,
                                                liveness,
                                                captured_locals,
                                                window_locals,
                                                no_spilled_temps,
                                                coalesced_slot_of,
                                                local_writes,
                                                borrow_callee_locals,
                                                borrow_callee_closures,
                                                plan,
                                                &existing_calls_3,
                                                &method_borrow_calls,
                                                sub,
                                                sub_sym,
                                                fallback_may_be_object,
                                                2,
                                            )
                                            && res.found_subs.iter().all(|&sl| {
                                                is_sole_phys(sl) && disjoint_from_mutations(sl)
                                            })
                                            && !res.sub_calls.iter().any(|&(c, _, _)| {
                                                linear_calls.iter().any(|&(lc, _)| lc == c)
                                            })
                                        {
                                            tx_accepted_subs.push((sub, sub_sym));
                                            if let Some(st) = sub_sym {
                                                tx_borrowed_local_types.push((sub, st));
                                            }
                                            tx_borrowed_local_types.extend(res.typed_subs);
                                            for (c_pc, arg_k, src) in res.sub_calls {
                                                borrow_calls.push((c_pc, arg_k, src, None));
                                            }
                                            method_borrow_calls.extend(res.sub_method_calls);
                                            clear_drops.extend(res.clear_drops);
                                            escape_after_reads.extend(res.escape_reads);
                                            for sl in res.found_subs {
                                                if !tx_borrowed_subs.contains(&sl) {
                                                    tx_borrowed_subs.push(sl);
                                                }
                                            }
                                        } else {
                                            if !tx_rejected_subs.contains(&sub) {
                                                tx_rejected_subs.push(sub);
                                            }
                                            escape_after_reads.push((
                                                fallback_term_pc,
                                                fallback_key,
                                                fallback_may_be_object,
                                            ));
                                        }
                                    }
                                    TreeReadOutcome::EscapeAfterRead {
                                        term_pc,
                                        field_key,
                                        may_be_object,
                                    } => {
                                        escape_after_reads.push((
                                            term_pc,
                                            field_key,
                                            may_be_object,
                                        ));
                                    }
                                }
                            }
                        } else if matches!(code[use_pc], Instruction::Drop) {
                            clear_drops.push(use_pc);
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
                    NonEscapeUse::BorrowCall {
                        call_pc,
                        arg_idx,
                        eager_get_pc,
                    } => {
                        if in_reuse_lit
                            || !no_spilled_temps
                            || linear_calls.iter().any(|&(c, _)| c == call_pc)
                        {
                            return false;
                        }
                        if let Some(e_pc) = eager_get_pc
                            && !is_safe_eager_borrow_arg_range(code, e_pc + 1, call_pc)
                        {
                            return false;
                        }
                        let merge_src = if eager_get_pc.is_some() {
                            PerceusSource::PreMaterialized
                        } else {
                            PerceusSource::Param(0)
                        };
                        if !can_merge_borrow_call(plan, call_pc, arg_idx, merge_src)
                            || borrow_calls
                                .iter()
                                .any(|&(c, k, _, _)| c == call_pc && k == arg_idx)
                        {
                            return false;
                        }
                        saw_object_read = true;
                        borrow_calls.push((call_pc, arg_idx, merge_src, eager_get_pc));
                        continue;
                    }
                    NonEscapeUse::BorrowMethodCall { call_pc, arg_idx } => {
                        if in_reuse_lit
                            || !no_spilled_temps
                            || !can_merge_method_borrow_call(plan, call_pc, arg_idx)
                            || method_borrow_calls
                                .iter()
                                .any(|&(c, k, _)| c == call_pc && k == arg_idx)
                        {
                            return false;
                        }
                        saw_object_read = true;
                        method_borrow_calls.push((call_pc, arg_idx, PerceusSource::Param(0)));
                        continue;
                    }
                }
            }
            if in_reuse_lit || (has_param0_reassignment && liveness.is_arg_live_out(pc, 0)) {
                return false;
            }
            escape_gets.insert(pc);
        }
    }

    if borrow_calls.iter().any(|&(call_pc, _, _, eager_pc)| {
        eager_pc.is_some_and(|e_pc| {
            let r = (e_pc + 1)..call_pc;
            escape_gets.iter().any(|ep| r.contains(ep))
                || linear_calls.iter().any(|&(c, _)| r.contains(&c))
        })
    }) {
        return false;
    }

    if !tx_borrowed_subs.is_empty()
        && tx_borrowed_subs.iter().any(|&sl| {
            escape_gets
                .iter()
                .any(|&ep| liveness.is_local_live_in(ep, sl) || liveness.is_local_live_out(ep, sl))
                || packed_write_pcs.iter().any(|&(pw_s, pw_e)| {
                    (pw_s..=pw_e).any(|q| {
                        liveness.is_local_live_in(q, sl) || liveness.is_local_live_out(q, sl)
                    })
                })
        })
    {
        return false;
    }

    if needs_tree_param0 && !tree_reads_ok {
        return false;
    }
    if needs_tree_param0
        && linear_calls.iter().any(|&(call_pc, eager_pc)| {
            let move_at = eager_pc.unwrap_or(call_pc);
            plan.eager_borrow_ranges
                .iter()
                .any(|r| r.contains(&move_at) || r.contains(&call_pc))
                || plan.perceus_calls.get(&call_pc).is_some_and(|ex| {
                    ex.borrowed_args
                        .iter()
                        .any(|&(_, s)| !matches!(s, PerceusSource::Param(_)))
                })
        })
    {
        return false;
    }
    if !saw_object_read {
        return false;
    }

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
            let from_arr_with = reuse_array_withs.iter().any(|(_, aw)| aw.call_pc + 1 == pc);
            let from_arr_op = reuse_array_ops
                .iter()
                .any(|(_, aop)| aop.end_pc() + 1 == pc);
            let from_linear_call =
                fusible(pc) && linear_calls.iter().any(|&(c_pc, _)| c_pc + 1 == pc);
            if !from_get_arg0
                && !from_reuse
                && !from_spread
                && !from_arr_with
                && !from_arr_op
                && !from_linear_call
            {
                drop_returns.insert(pc);
            }
        }
    }

    plan.unit_perceus_unique = true;
    if needs_tree_param0 {
        plan.unit_perceus_flags |= oxide_core::bytecode::perceus_flags::TREE_PARAM0;
    }
    for (al, sym) in alias_local_types.into_iter().chain(tx_borrowed_local_types) {
        if let Some(slot) = local_types.get_mut(usize::from(al))
            && slot.is_none()
        {
            *slot = Some(sym);
        }
    }
    let alias_list: Vec<u16> = field_aliases.keys().copied().collect();
    if !alias_list.is_empty() {
        for &al in &alias_list {
            if !plan.clear_borrowed_before_return.contains(&al) {
                plan.clear_borrowed_before_return.push(al);
            }
        }
        for &esc_pc in &escape_gets {
            plan.clear_locals_before_pc
                .entry(esc_pc)
                .or_default()
                .extend_from_slice(&alias_list);
        }
        for &(obj_pc, _) in &reuse_lits {
            plan.clear_locals_before_pc
                .entry(obj_pc)
                .or_default()
                .extend_from_slice(&alias_list);
        }
        for &(cand_get_pc, _) in &reuse_array_withs {
            plan.clear_locals_before_pc
                .entry(cand_get_pc)
                .or_default()
                .extend_from_slice(&alias_list);
        }
        for &(start_pc, _) in &reuse_array_ops {
            plan.clear_locals_before_pc
                .entry(start_pc)
                .or_default()
                .extend_from_slice(&alias_list);
        }
        for &(call_pc, eager_pc) in &linear_calls {
            plan.clear_locals_before_pc
                .entry(eager_pc.unwrap_or(call_pc))
                .or_default()
                .extend_from_slice(&alias_list);
        }
    }
    if !tx_borrowed_subs.is_empty() {
        for &sl in &tx_borrowed_subs {
            if !plan.clear_borrowed_before_return.contains(&sl) {
                plan.clear_borrowed_before_return.push(sl);
            }
        }
        let push_clear = |map: &mut FxHashMap<usize, Vec<u16>>, at_pc: usize, subs: &[u16]| {
            let entry = map.entry(at_pc).or_default();
            for &sl in subs {
                if !entry.contains(&sl) {
                    entry.push(sl);
                }
            }
        };
        for &esc_pc in &escape_gets {
            push_clear(&mut plan.clear_locals_before_pc, esc_pc, &tx_borrowed_subs);
        }
        for &(pw_pc, _) in &packed_write_pcs {
            push_clear(&mut plan.clear_locals_before_pc, pw_pc, &tx_borrowed_subs);
        }
        for &(obj_pc, _) in &reuse_lits {
            push_clear(&mut plan.clear_locals_before_pc, obj_pc, &tx_borrowed_subs);
        }
        for &(obj_pc, _) in &reuse_spreads {
            push_clear(&mut plan.clear_locals_before_pc, obj_pc, &tx_borrowed_subs);
        }
        for &(cand_get_pc, _) in &reuse_array_withs {
            push_clear(
                &mut plan.clear_locals_before_pc,
                cand_get_pc,
                &tx_borrowed_subs,
            );
        }
        for &(start_pc, _) in &reuse_array_ops {
            push_clear(
                &mut plan.clear_locals_before_pc,
                start_pc,
                &tx_borrowed_subs,
            );
        }
        for &(call_pc, eager_pc) in &linear_calls {
            push_clear(
                &mut plan.clear_locals_before_pc,
                eager_pc.unwrap_or(call_pc),
                &tx_borrowed_subs,
            );
        }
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
    for (call_pc, arg_idx, src, eager_get_pc) in borrow_calls {
        if let Some(e_pc) = eager_get_pc {
            plan.eager_borrow_arg_pcs
                .insert(e_pc, PerceusSource::Param(0));
            plan.eager_borrow_ranges.push((e_pc + 1)..call_pc);
            merge_borrow_call(plan, call_pc, arg_idx, PerceusSource::PreMaterialized);
        } else {
            merge_borrow_call(plan, call_pc, arg_idx, src);
        }
    }
    for (call_pc, arg_idx, src) in method_borrow_calls {
        merge_method_borrow_call(plan, call_pc, arg_idx, src);
    }
    for (term_pc, field_key, may_be_object) in escape_after_reads {
        if plan.escape_after_read_pcs.insert(term_pc) {
            plan.escape_read_warnings
                .push((term_pc, field_key, may_be_object));
        }
    }
    for (call_pc, eager_pc) in linear_calls {
        if let Some(e_pc) = eager_pc {
            plan.eager_move_arg_pcs
                .insert(e_pc, PerceusSource::Param(0));
            merge_linear_call(plan, call_pc, PerceusSource::PreMaterialized);
        } else {
            merge_linear_call(plan, call_pc, PerceusSource::Param(0));
        }
        if needs_tree_param0 {
            plan.tree_return_calls.insert(call_pc);
        }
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
        if needs_tree_param0 {
            sp.tree_mode = true;
        }
        if !alias_list.is_empty() {
            plan.spread_clear_aliases.insert(obj_pc, alias_list.clone());
        }
        spread_ranges.push(obj_pc..=sp.last_pc);
        plan.reuse_spreads.insert(obj_pc, sp);
    }
    for (cand_get_pc, aw) in reuse_array_withs {
        spread_ranges.push(cand_get_pc..=aw.call_pc);
        plan.reuse_array_withs.insert(cand_get_pc, aw);
    }
    for (start_pc, aop) in reuse_array_ops {
        spread_ranges.push(start_pc..=aop.end_pc());
        plan.reuse_array_ops.insert(start_pc, aop);
    }
    true
}

fn find_arg0_at_depth(
    code: &[Instruction],
    analysis: &Analysis,
    end_pc: usize,
    target_depth: u32,
) -> Option<usize> {
    for pc in (0..end_pc).rev() {
        let d = analysis.depth[pc]?;
        if d == target_depth
            && ((pc + 1)..end_pc).all(|q| analysis.depth[q].is_some_and(|qd| qd > target_depth))
        {
            return matches!(code[pc], Instruction::GetArg(0)).then_some(pc);
        }
        if d < target_depth {
            return None;
        }
    }
    None
}

fn find_local_at_depth(
    code: &[Instruction],
    analysis: &Analysis,
    end_pc: usize,
    target_depth: u32,
    local: u16,
) -> Option<usize> {
    for pc in (0..end_pc).rev() {
        let d = analysis.depth[pc]?;
        if d == target_depth
            && ((pc + 1)..end_pc).all(|q| analysis.depth[q].is_some_and(|qd| qd > target_depth))
        {
            return matches!(
                code[pc],
                Instruction::GetLocal(x) | Instruction::GetLocalCheck(x) if x == local
            )
            .then_some(pc);
        }
        if d < target_depth {
            return None;
        }
    }
    None
}

/// Identifies formal parameters `0..min(argument_count, 8)` that are strictly
/// read-only borrowed (`CodeUnit::borrow_args`), allowing callers to pass
/// `rc == 1` objects via `CallPerceus` without saturating `rc` to `255`.
#[allow(clippy::too_many_arguments)]
fn try_plan_borrowed_params(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_arguments: &[bool],
    no_spilled_temps: bool,
    spread_ranges: &[std::ops::RangeInclusive<usize>],
    borrow_callee_locals: &FxHashMap<u16, u8>,
    borrow_callee_closures: &FxHashMap<u16, u8>,
    plan: &mut PerceusPlan,
) {
    let code = function.code();
    let metadata = function.metadata();
    let arg_limit = usize::from(metadata.argument_count).min(8);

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
        if arg_idx == 0 && plan.unit_perceus_unique {
            continue;
        }
        let declared_borrow_p0 =
            arg_idx == 0 && plan.declared_ownership == DeclaredOwnership::TreeBorrow;
        // Primitive parameters (`number`, `boolean`, `string`) and `Shared<T>` islands (`D18`,
        // already `rc == 255` shared JS values) are never Perceus-unique heap containers;
        // skipping them avoids polluting `borrow_args` on `(s: S, ctx: number)` or `(s: S, sh: Shared<U>)`.
        if !declared_borrow_p0
            && (metadata.ts_param_hints[arg_idx].is_guaranteed_primitive()
                || metadata.ts_param_hints[arg_idx] == TsTypeHint::Shared)
        {
            continue;
        }
        if captured_arguments.get(arg_idx).copied().unwrap_or(true) {
            continue;
        }
        let has_param_sym =
            declared_borrow_p0 || SymType::from_hint(metadata.ts_param_hints[arg_idx]).is_some();
        let arg_u16 = arg_idx as u16;
        let source = PerceusSource::Param(arg_u16);

        let mut ok = true;
        let mut saw_borrowable_read = declared_borrow_p0;
        let mut pending_drops = Vec::new();
        let mut pending_gotos = Vec::new();
        let mut pending_calls: Vec<(usize, u8, Option<usize>)> = Vec::new();
        let mut pending_method_calls: Vec<(usize, u8)> = Vec::new();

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
                        if matches!(code[use_pc], Instruction::Drop) {
                            pending_drops.push(use_pc);
                        }
                        if has_param_sym
                            || matches!(
                                code[use_pc],
                                Instruction::GetField(_)
                                    | Instruction::GetArrayEl
                                    | Instruction::IsUndefinedOrNull
                                    | Instruction::StrictEq
                                    | Instruction::StrictNeq
                            )
                        {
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
                        eager_get_pc,
                    } => {
                        let Instruction::Call(call_argc) = code[call_pc] else {
                            ok = false;
                            break;
                        };
                        let param_is_non_obj_prim = metadata
                            .ts_param_hints
                            .get(arg_idx)
                            .is_some_and(|h| h.is_guaranteed_primitive());
                        if in_spread
                            || !no_spilled_temps
                            || ((!has_param_sym
                                || (plan.declared_ownership == DeclaredOwnership::TreeBorrow
                                    && !param_is_non_obj_prim))
                                && !plan.unit_perceus_unique
                                && !known_callee_borrows_arg(
                                    code,
                                    analysis,
                                    call_pc,
                                    call_argc,
                                    call_arg,
                                    borrow_callee_locals,
                                    borrow_callee_closures,
                                ))
                        {
                            ok = false;
                            break;
                        }
                        let merge_src = if eager_get_pc.is_some() {
                            PerceusSource::PreMaterialized
                        } else {
                            source
                        };
                        if !can_merge_borrow_call(plan, call_pc, call_arg, merge_src)
                            || pending_calls
                                .iter()
                                .any(|&(c, k, _)| c == call_pc && k == call_arg)
                        {
                            ok = false;
                            break;
                        }
                        saw_borrowable_read = true;
                        pending_calls.push((call_pc, call_arg, eager_get_pc));
                    }
                    NonEscapeUse::BorrowMethodCall {
                        call_pc,
                        arg_idx: call_arg,
                    } => {
                        let param_is_non_obj_prim = metadata
                            .ts_param_hints
                            .get(arg_idx)
                            .is_some_and(|h| h.is_guaranteed_primitive());
                        if in_spread
                            || !no_spilled_temps
                            || (!has_param_sym && !plan.unit_perceus_unique)
                            || (plan.declared_ownership == DeclaredOwnership::TreeBorrow
                                && !param_is_non_obj_prim)
                            || !can_merge_method_borrow_call(plan, call_pc, call_arg)
                            || pending_method_calls
                                .iter()
                                .any(|&(c, k)| c == call_pc && k == call_arg)
                        {
                            ok = false;
                            break;
                        }
                        saw_borrowable_read = true;
                        pending_method_calls.push((call_pc, call_arg));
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
            for (call_pc, call_arg, eager_get_pc) in pending_calls {
                if let Some(e_pc) = eager_get_pc {
                    plan.eager_borrow_arg_pcs.insert(e_pc, source);
                    merge_borrow_call(plan, call_pc, call_arg, PerceusSource::PreMaterialized);
                } else {
                    merge_borrow_call(plan, call_pc, call_arg, source);
                }
            }
            for (call_pc, call_arg) in pending_method_calls {
                merge_method_borrow_call(plan, call_pc, call_arg, source);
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
        let Some(d) = analysis.depth[pc] else {
            return false;
        };
        if d < callee_depth {
            return false;
        }
        if d == callee_depth
            && ((pc + 1)..call_pc).all(|q| analysis.depth[q].is_some_and(|qd| qd > callee_depth))
        {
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
    let mut write_template_pcs = Vec::new();
    let mut write_put_pcs = Vec::new();

    struct ReadUse {
        drop_pc: Option<usize>,
        chained_drop_pc: Option<usize>,
    }
    let mut reads = Vec::new();
    let mut clear_drops = Vec::new();
    let mut borrow_gotos = Vec::new();
    let mut borrow_calls = Vec::new();
    let mut method_borrow_calls = Vec::new();
    let mut needs_string_only_for_calls = false;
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
            } else if let Some(&(tpl_pc, start)) = producers.template_for_put.get(&pc) {
                write_template_pcs.push(tpl_pc);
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
                        use_pc,
                        drop_pc,
                        chained_drop_pc,
                    } => {
                        if matches!(code[use_pc], I::Add) {
                            needs_string_only_for_calls = true;
                        }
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
                    NonEscapeUse::BorrowCall {
                        call_pc,
                        arg_idx,
                        eager_get_pc,
                    } => {
                        let Instruction::Call(argc) = code[call_pc] else {
                            return false;
                        };
                        let known_borrows = known_callee_borrows_arg(
                            code,
                            analysis,
                            call_pc,
                            argc,
                            arg_idx,
                            producers.borrow_callee_locals,
                            producers.borrow_callee_closures,
                        );
                        if eager_get_pc.is_some()
                            || !no_spilled_temps
                            || !can_merge_borrow_call(plan, call_pc, arg_idx, source)
                            || borrow_calls
                                .iter()
                                .any(|&(c, k)| c == call_pc && k == arg_idx)
                        {
                            return false;
                        }
                        if !known_borrows {
                            needs_string_only_for_calls = true;
                        }
                        borrow_calls.push((call_pc, arg_idx));
                        reads.push(ReadUse {
                            drop_pc: Some(call_pc),
                            chained_drop_pc: None,
                        });
                    }
                    NonEscapeUse::BorrowMethodCall { call_pc, arg_idx } => {
                        if !no_spilled_temps
                            || !can_merge_method_borrow_call(plan, call_pc, arg_idx)
                            || method_borrow_calls
                                .iter()
                                .any(|&(c, k)| c == call_pc && k == arg_idx)
                        {
                            return false;
                        }
                        needs_string_only_for_calls = true;
                        method_borrow_calls.push((call_pc, arg_idx));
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
    let is_string_only_local = (!write_concat_pcs.is_empty() || !write_template_pcs.is_empty())
        && write_obj_pcs.is_empty()
        && write_new_pcs.is_empty()
        && write_array_pcs.is_empty();
    if needs_string_only_for_calls && !is_string_only_local {
        return false;
    }

    let mut owned_children: Vec<(usize, usize)> = Vec::new();
    let only_plain_objs = !write_obj_pcs.is_empty()
        && write_new_pcs.is_empty()
        && write_array_pcs.is_empty()
        && write_concat_pcs.is_empty()
        && write_template_pcs.is_empty()
        && clear_drops.is_empty()
        && borrow_calls.is_empty()
        && method_borrow_calls.is_empty();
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
    for tpl_pc in write_template_pcs {
        plan.perceus_method_calls
            .entry(tpl_pc)
            .or_default()
            .unique_return = true;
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
    for (call_pc, arg_idx) in method_borrow_calls {
        merge_method_borrow_call(plan, call_pc, arg_idx, source);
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
    local_type: Option<SymType>,
    entry_param0: Option<(usize, usize, u16)>,
    obj_for_put: &FxHashMap<usize, usize>,
    array_for_put: &FxHashMap<usize, (usize, usize)>,
    spread_obj_for_put: &FxHashMap<usize, usize>,
    borrow_callee_locals: &FxHashMap<u16, u8>,
    borrow_callee_closures: &FxHashMap<u16, u8>,
    spread_ranges: &mut Vec<std::ops::RangeInclusive<usize>>,
    tree_locals: &mut FxHashSet<u16>,
    state_init_obj_local: &mut FxHashMap<usize, u16>,
    plan: &mut PerceusPlan,
) -> bool {
    let code = function.code();
    let len = code.len();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];
    let ts_schemas = function.ts_schemas();
    let local_schema = local_type.and_then(SymType::as_struct);
    let has_nested_schema = local_type.is_some_and(|ty| ty.is_heap_tree(ts_schemas));
    let empty_aliases = FxHashMap::default();

    let mut init_obj_pcs = Vec::new();
    let mut init_array_pcs = Vec::new();
    let mut from_param0 = false;
    let mut self_reuse_lits = Vec::new();
    let mut self_spread_lits = Vec::new();
    let mut self_array_withs = Vec::new();
    let mut self_array_ops = Vec::new();
    let mut linear_calls: Vec<(usize, Option<usize>)> = Vec::new();
    let mut consumed_get_pcs = FxHashSet::default();
    let mut has_nested_spread = false;
    let source = PerceusSource::Local(local);
    let is_entry_param0 = entry_param0.is_some();
    let allow_linear_tail_return = is_entry_param0
        && (plan.declared_ownership == DeclaredOwnership::TreeUniqueInOut
            || (local_type.is_some()
                && SymType::from_hint(function.metadata().ts_return_hint) == local_type));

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

            // Case 0: Entry `let acc = param0;`.
            if let Some((_, init_put_pc, _)) = entry_param0
                && pc == init_put_pc
            {
                from_param0 = true;
                matched = true;
            }

            // Case 1a: Preceded by a plain literal `{ ... }` ending at `pc - 1`.
            if !matched
                && pc > 0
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
                    && local_type.and_then(SymType::as_struct).is_none_or(|l_sid| {
                        match_ts_schema(function, &keys, Some(l_sid)) == Some(l_sid)
                    })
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

            // Case 1a-arr: Initialized by an array literal `[ ... ]`.
            if !matched
                && pc > 0
                && fusible(pc)
                && let Some(&(arr_pc, start_pc)) = array_for_put.get(&pc)
            {
                let catch_safe = !(start_pc..=pc).any(|k| liveness.is_local_catch_live(k, local));
                let reads_local = (start_pc..pc).any(|k| insn_touches_local(&code[k], local));
                let is_first_init = !reads_local
                    && !liveness.is_local_live_in(start_pc, local)
                    && (matches!(*insn, Instruction::InitializeLocal(_))
                        || !(0..start_pc).any(|k| {
                            analysis.depth[k].is_some() && insn_touches_local(&code[k], local)
                        }));
                if is_first_init && catch_safe {
                    init_array_pcs.push(arr_pc);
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
                    liveness,
                    cand_obj,
                    max_spread,
                    ReuseCandidate::Local(local),
                    has_nested_schema,
                    local_schema,
                    &empty_aliases,
                )
                && sp.last_pc == pc - 1
                && !(cand_obj..=pc).any(|k| liveness.is_local_catch_live(k, local))
            {
                consumed_get_pcs.insert(cand_obj + 1);
                for nest in &sp.nested {
                    has_nested_spread = true;
                    match nest {
                        NestedFieldUpdate::InlineSpread { inner_obj_pc, .. } => {
                            consumed_get_pcs.insert(*inner_obj_pc + 1);
                        }
                        NestedFieldUpdate::LinearCall { get_cand_pc, .. } => {
                            consumed_get_pcs.insert(*get_cand_pc);
                        }
                        NestedFieldUpdate::ArrayWith {
                            get_cand_pc,
                            elem_update,
                            ..
                        } => {
                            consumed_get_pcs.insert(*get_cand_pc);
                            if let Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) =
                                elem_update
                            {
                                consumed_get_pcs.insert(*elem_obj_pc + 1);
                            } else if let Some(ArrayElemUpdate::LinearCall {
                                elem_get_cand_pc,
                                ..
                            }) = elem_update
                            {
                                consumed_get_pcs.insert(*elem_get_cand_pc);
                            }
                        }
                        NestedFieldUpdate::ArrayOp {
                            cand_get_pc, kind, ..
                        } => {
                            consumed_get_pcs.insert(*cand_get_pc);
                            if let LinearArrayOpKind::Swap {
                                idx_i_pc, idx_j_pc, ..
                            } = kind
                            {
                                consumed_get_pcs.insert(*idx_i_pc + 1);
                                consumed_get_pcs.insert(*idx_j_pc + 5);
                            }
                        }
                    }
                }
                self_spread_lits.push((cand_obj, sp));
                matched = true;
            }

            // Case 1c-push: Preceded by `[...local, val]` (`Instruction::Drop` at `pc - 1`).
            if !matched
                && no_spilled_temps
                && pc >= 7
                && fusible(pc)
                && matches!(code[pc - 1], Instruction::Drop)
                && let Some(drop_depth) = analysis.depth[pc - 1]
                && let Some(arr_base) = drop_depth.checked_sub(2)
                && let Some(start_pc) = find_expr_start(analysis, pc - 1, arr_base)
                && !spread_ranges.iter().any(|r| r.contains(&start_pc))
                && !(start_pc..=pc).any(|k| liveness.is_local_catch_live(k, local))
                && let Some((cand_get_pc, aop)) = scan_reuse_array_op(
                    function,
                    analysis,
                    start_pc,
                    pc - 1,
                    ReuseCandidate::Local(local),
                )
            {
                consumed_get_pcs.insert(cand_get_pc);
                has_nested_spread = true;
                self_array_ops.push((start_pc, aop));
                matched = true;
            }

            // Case 1c: Preceded by linear array op (`slice` / `toSpliced` / swap `with`)
            // or `local.with(idx, ...)` (`CallMethod(2 | 3)` at `pc - 1`).
            if !matched
                && no_spilled_temps
                && pc >= 4
                && fusible(pc)
                && let Instruction::CallMethod(argc @ (2 | 3)) = code[pc - 1]
                && let Some(call_depth) = analysis.depth[pc - 1]
                && let Some(arr_base) = call_depth.checked_sub(2 + u32::from(argc))
                && let Some(cand_get_pc) =
                    find_local_at_depth(code, analysis, pc - 1, arr_base, local)
                && !spread_ranges.iter().any(|r| r.contains(&cand_get_pc))
                && !(cand_get_pc..=pc).any(|k| liveness.is_local_catch_live(k, local))
            {
                if let Some((_, aop)) = scan_reuse_array_op(
                    function,
                    analysis,
                    cand_get_pc,
                    pc - 1,
                    ReuseCandidate::Local(local),
                ) {
                    consumed_get_pcs.insert(cand_get_pc);
                    if let LinearArrayOpKind::Swap {
                        idx_i_pc, idx_j_pc, ..
                    } = aop.kind
                    {
                        consumed_get_pcs.insert(idx_i_pc + 1);
                        consumed_get_pcs.insert(idx_j_pc + 5);
                    }
                    has_nested_spread = true;
                    self_array_ops.push((cand_get_pc, aop));
                    matched = true;
                } else if argc == 2
                    && let Some(aw) = scan_reuse_array_with(
                        function,
                        analysis,
                        cand_get_pc,
                        pc - 1,
                        ReuseCandidate::Local(local),
                    )
                {
                    consumed_get_pcs.insert(cand_get_pc);
                    match &aw.elem_update {
                        Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) => {
                            consumed_get_pcs.insert(*elem_obj_pc + 1);
                        }
                        Some(ArrayElemUpdate::LinearCall {
                            elem_get_cand_pc, ..
                        }) => {
                            consumed_get_pcs.insert(*elem_get_cand_pc);
                        }
                        None => {}
                    }
                    has_nested_spread = true;
                    self_array_withs.push((cand_get_pc, aw));
                    matched = true;
                }
            }

            // Case 2: Preceded by `Call(argc)` (`1..=255`) with `local` passed linearly as arg 0.
            if !matched
                && no_spilled_temps
                && pc >= 3
                && fusible(pc)
                && let Instruction::Call(argc) = code[pc - 1]
                && (1..=255).contains(&argc)
            {
                let call_pc = pc - 1;
                if !spread_ranges.iter().any(|r| r.contains(&call_pc))
                    && can_merge_linear_call(plan, call_pc, source)
                    && let Some((get_s_pc, needs_eager)) =
                        find_perceus_call_arg0_source(code, analysis, call_pc, argc, source)
                    && !(get_s_pc..=pc).any(|k| liveness.is_local_catch_live(k, local))
                    && !((get_s_pc + 1)..pc).any(|k| insn_writes_source(&code[k], source))
                {
                    consumed_get_pcs.insert(get_s_pc);
                    linear_calls.push((call_pc, needs_eager.then_some(get_s_pc)));
                    matched = true;
                }
            }

            if !matched {
                return false;
            }
        } else if allow_linear_tail_return
            && matches!(*insn, Instruction::Return)
            && no_spilled_temps
            && pc >= 3
            && fusible(pc)
            && !liveness.is_local_live_out(pc - 1, local)
        {
            if let Instruction::Call(argc) = code[pc - 1]
                && (1..=255).contains(&argc)
            {
                let call_pc = pc - 1;
                if !spread_ranges.iter().any(|r| r.contains(&call_pc))
                    && !known_callee_borrows_arg(
                        code,
                        analysis,
                        call_pc,
                        argc,
                        0,
                        borrow_callee_locals,
                        borrow_callee_closures,
                    )
                    && can_merge_linear_call(plan, call_pc, source)
                    && let Some((get_s_pc, needs_eager)) =
                        find_perceus_call_arg0_source(code, analysis, call_pc, argc, source)
                    && !(get_s_pc..=pc).any(|k| liveness.is_local_catch_live(k, local))
                    && !((get_s_pc + 1)..pc).any(|k| insn_writes_source(&code[k], source))
                {
                    consumed_get_pcs.insert(get_s_pc);
                    linear_calls.push((call_pc, needs_eager.then_some(get_s_pc)));
                }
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

    let has_init = !init_obj_pcs.is_empty() || !init_array_pcs.is_empty() || from_param0;
    let has_update = !self_reuse_lits.is_empty()
        || !self_spread_lits.is_empty()
        || !self_array_withs.is_empty()
        || !self_array_ops.is_empty()
        || !linear_calls.is_empty();
    if !has_init || !has_update {
        return false;
    }

    let declared_tree_acc =
        from_param0 && plan.declared_ownership == DeclaredOwnership::TreeUniqueInOut;
    let wants_tree_local = has_nested_spread
        || !self_array_withs.is_empty()
        || !self_array_ops.is_empty()
        || has_nested_schema
        || declared_tree_acc;

    let mut escape_gets = Vec::new();
    let mut linear_return_gets = FxHashSet::default();
    let mut clear_drops = Vec::new();
    let mut borrow_gotos = Vec::new();
    let mut borrow_calls: Vec<(usize, u8, PerceusSource, Option<usize>)> = Vec::new();
    let mut method_borrow_calls: Vec<(usize, u8, PerceusSource)> = Vec::new();
    let mut escape_after_reads: Vec<(usize, Option<u32>, bool)> = Vec::new();
    let mut tree_reads_ok = wants_tree_local;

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
                .any(|(start, sp)| (*start..=sp.last_pc).contains(&pc))
                || self_array_withs
                    .iter()
                    .any(|(start, aw)| (*start..=aw.call_pc).contains(&pc))
                || self_array_ops
                    .iter()
                    .any(|(start, aop)| (*start..=aop.end_pc()).contains(&pc));
            let in_other_spread = spread_ranges.iter().any(|r| r.contains(&pc));
            if from_param0
                && !in_own_spread
                && !in_other_spread
                && fusible(pc + 1)
                && matches!(code[pc + 1], Instruction::Return)
                && !liveness.is_local_live_out(pc, local)
            {
                linear_return_gets.insert(pc);
                continue;
            }
            if let Some(use_kind) =
                classify_non_escaping_use(code, analysis, pc, source, false, true)
            {
                match use_kind {
                    NonEscapeUse::Read { use_pc, .. } => {
                        if matches!(code[use_pc], Instruction::Drop) {
                            clear_drops.push(use_pc);
                        } else if tree_reads_ok
                            && matches!(
                                code[use_pc],
                                Instruction::GetField(_) | Instruction::GetArrayEl
                            )
                        {
                            let chain = plan_tree_read_chain(
                                function,
                                analysis,
                                local_type,
                                use_pc,
                                no_spilled_temps,
                                false,
                                borrow_callee_locals,
                                borrow_callee_closures,
                            );
                            clear_drops.extend(chain.clear_drops);
                            match chain.outcome {
                                TreeReadOutcome::ZeroEscape => {}
                                TreeReadOutcome::BorrowCall {
                                    call_pc,
                                    arg_idx,
                                    is_method,
                                    term_pc,
                                    field_key,
                                    may_be_object,
                                } => {
                                    if !is_method
                                        && linear_calls.iter().all(|&(c, _)| c != call_pc)
                                        && can_merge_borrow_call(
                                            plan,
                                            call_pc,
                                            arg_idx,
                                            PerceusSource::PreMaterialized,
                                        )
                                        && !borrow_calls
                                            .iter()
                                            .any(|&(c, k, _, _)| c == call_pc && k == arg_idx)
                                    {
                                        borrow_calls.push((
                                            call_pc,
                                            arg_idx,
                                            PerceusSource::PreMaterialized,
                                            None,
                                        ));
                                    } else if is_method
                                        && can_merge_method_borrow_call(plan, call_pc, arg_idx)
                                        && !method_borrow_calls
                                            .iter()
                                            .any(|&(c, k, _)| c == call_pc && k == arg_idx)
                                    {
                                        method_borrow_calls.push((
                                            call_pc,
                                            arg_idx,
                                            PerceusSource::PreMaterialized,
                                        ));
                                    } else {
                                        escape_after_reads.push((
                                            term_pc,
                                            field_key,
                                            may_be_object,
                                        ));
                                    }
                                }
                                TreeReadOutcome::SubLocal {
                                    fallback_term_pc,
                                    fallback_key,
                                    fallback_may_be_object,
                                    ..
                                } => {
                                    escape_after_reads.push((
                                        fallback_term_pc,
                                        fallback_key,
                                        fallback_may_be_object,
                                    ));
                                }
                                TreeReadOutcome::EscapeAfterRead {
                                    term_pc,
                                    field_key,
                                    may_be_object,
                                } => {
                                    escape_after_reads.push((term_pc, field_key, may_be_object));
                                }
                            }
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
                    NonEscapeUse::BorrowCall {
                        call_pc,
                        arg_idx,
                        eager_get_pc,
                    } => {
                        let eager_ok = eager_get_pc.is_none_or(|e_pc| {
                            is_safe_eager_borrow_arg_range(code, e_pc + 1, call_pc)
                        });
                        let merge_src = if eager_get_pc.is_some() {
                            PerceusSource::PreMaterialized
                        } else {
                            source
                        };
                        if in_own_spread
                            || in_other_spread
                            || !eager_ok
                            || !no_spilled_temps
                            || linear_calls.iter().any(|&(c, _)| c == call_pc)
                            || !can_merge_borrow_call(plan, call_pc, arg_idx, merge_src)
                            || borrow_calls
                                .iter()
                                .any(|&(c, k, _, _)| c == call_pc && k == arg_idx)
                        {
                            // Fall through to escape check if dead-after.
                        } else {
                            borrow_calls.push((call_pc, arg_idx, merge_src, eager_get_pc));
                            continue;
                        }
                    }
                    NonEscapeUse::BorrowMethodCall { call_pc, arg_idx } => {
                        if in_own_spread
                            || in_other_spread
                            || !no_spilled_temps
                            || !can_merge_method_borrow_call(plan, call_pc, arg_idx)
                            || method_borrow_calls
                                .iter()
                                .any(|&(c, k, _)| c == call_pc && k == arg_idx)
                        {
                            // Fall through to escape check if dead-after.
                        } else {
                            method_borrow_calls.push((call_pc, arg_idx, source));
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

    if escape_gets
        .iter()
        .any(|ep| plan.eager_borrow_ranges.iter().any(|r| r.contains(ep)))
        || borrow_calls.iter().any(|&(call_pc, _, _, eager_pc)| {
            eager_pc.is_some_and(|e_pc| {
                let r = (e_pc + 1)..call_pc;
                escape_gets.iter().any(|ep| r.contains(ep))
                    || linear_calls.iter().any(|&(c, _)| r.contains(&c))
                    || plan
                        .escape_param0_at_get_arg
                        .iter()
                        .any(|ep| r.contains(ep))
                    || plan.escape_local_at_get.iter().any(|ep| r.contains(ep))
            })
        })
    {
        return false;
    }

    if has_nested_spread && !tree_reads_ok {
        return false;
    }
    let has_linear_tail_return = linear_calls
        .iter()
        .any(|&(c, _)| fusible(c + 1) && matches!(code[c + 1], Instruction::Return));
    if from_param0 && linear_return_gets.is_empty() && !has_linear_tail_return {
        return false;
    }

    let is_tree_local = tree_reads_ok && wants_tree_local;
    if is_tree_local
        && linear_calls.iter().any(|&(call_pc, eager_pc)| {
            let move_at = eager_pc.unwrap_or(call_pc);
            plan.eager_borrow_ranges
                .iter()
                .any(|r| r.contains(&move_at) || r.contains(&call_pc))
                || plan.perceus_calls.get(&call_pc).is_some_and(|ex| {
                    ex.borrowed_args
                        .iter()
                        .any(|&(_, s)| !matches!(s, PerceusSource::Param(_)))
                })
        })
    {
        return false;
    }

    if let Some((arg_pc, put_pc, _)) = entry_param0 {
        plan.unit_perceus_unique = true;
        plan.unit_borrow_args &= !1;
        if is_tree_local {
            plan.unit_perceus_flags |= oxide_core::bytecode::perceus_flags::TREE_PARAM0;
        }
        plan.move_param0_to_local = Some((arg_pc, put_pc, local));
        for &ret_get_pc in &linear_return_gets {
            plan.linear_return_get_pcs.insert(ret_get_pc);
        }
        for (pc, insn) in code.iter().enumerate() {
            if analysis.depth[pc].is_some()
                && matches!(insn, Instruction::Return)
                && !(pc > 0
                    && fusible(pc)
                    && (linear_return_gets.contains(&(pc - 1))
                        || linear_calls.iter().any(|&(c, _)| c + 1 == pc)))
            {
                plan.drop_local_before_return.insert(pc, local);
            }
        }
    }

    for obj_pc in init_obj_pcs {
        plan.tracked_object_pcs.insert(obj_pc);
        state_init_obj_local.insert(obj_pc, local);
    }
    for arr_pc in init_array_pcs {
        if is_tree_local {
            plan.tree_array_pcs.insert(arr_pc);
        } else {
            plan.tracked_array_pcs.insert(arr_pc);
        }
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
    for (cand_get_pc, aw) in self_array_withs {
        spread_ranges.push(cand_get_pc..=aw.call_pc);
        plan.reuse_array_withs.insert(cand_get_pc, aw);
    }
    for (start_pc, aop) in self_array_ops {
        spread_ranges.push(start_pc..=aop.end_pc());
        plan.reuse_array_ops.insert(start_pc, aop);
    }
    for (call_pc, eager_pc) in linear_calls {
        if let Some(e_pc) = eager_pc {
            plan.eager_move_arg_pcs.insert(e_pc, source);
            merge_linear_call(plan, call_pc, PerceusSource::PreMaterialized);
        } else {
            merge_linear_call(plan, call_pc, source);
        }
        if is_tree_local {
            plan.tree_return_calls.insert(call_pc);
        }
    }
    if is_tree_local {
        tree_locals.insert(local);
        for (term_pc, field_key, may_be_object) in escape_after_reads {
            if plan.escape_after_read_pcs.insert(term_pc) {
                plan.escape_read_warnings
                    .push((term_pc, field_key, may_be_object));
            }
        }
    }
    for (call_pc, arg_idx, src, eager_get_pc) in borrow_calls {
        if let Some(e_pc) = eager_get_pc {
            plan.eager_borrow_arg_pcs.insert(e_pc, source);
            plan.eager_borrow_ranges.push((e_pc + 1)..call_pc);
            merge_borrow_call(plan, call_pc, arg_idx, PerceusSource::PreMaterialized);
        } else {
            merge_borrow_call(plan, call_pc, arg_idx, src);
        }
    }
    for (call_pc, arg_idx, src) in method_borrow_calls {
        merge_method_borrow_call(plan, call_pc, arg_idx, src);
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

/// Matches `<callee expr>; <GetArg(0)|GetLocal(local)>; <argc-1 self-contained args>; Call(argc)` at `call_pc`.
/// Returns `Some((get_pc, needs_eager_move))`.
fn find_perceus_call_arg0_source(
    code: &[Instruction],
    analysis: &Analysis,
    call_pc: usize,
    argc: u16,
    source: PerceusSource,
) -> Option<(usize, bool)> {
    let call_depth = analysis.depth[call_pc]?;
    let arg0_depth = call_depth.checked_sub(u32::from(argc))?;
    let callee_depth = arg0_depth.checked_sub(1)?;

    for pc in (0..call_pc).rev() {
        let d = analysis.depth[pc]?;
        if d < arg0_depth {
            return None;
        }
        if d == arg0_depth
            && ((pc + 1)..call_pc).all(|q| analysis.depth[q].is_some_and(|qd| qd > arg0_depth))
        {
            let matches_src = match (source, &code[pc]) {
                (PerceusSource::Param(p), Instruction::GetArg(a)) => *a == p,
                (
                    PerceusSource::Local(l),
                    Instruction::GetLocal(x) | Instruction::GetLocalCheck(x),
                ) => *x == l,
                _ => false,
            };
            if !matches_src || analysis.label[pc] || pc == 0 {
                return None;
            }
            if analysis.depth[pc - 1].is_none_or(|prev| prev < callee_depth) {
                return None;
            }
            let needs_eager = range_has_materialize(code, analysis, pc + 1, call_pc);
            let touches_src =
                ((pc + 1)..call_pc).any(|q| insn_reads_or_writes_source(&code[q], source));
            if touches_src
                && (needs_eager
                    || ((pc + 1)..call_pc).any(|q| {
                        insn_writes_source(&code[q], source)
                            || matches!(code[q], Instruction::Call(_) | Instruction::CallMethod(_))
                            || (insn_reads_or_writes_source(&code[q], source)
                                && !matches!(
                                    classify_non_escaping_use(
                                        code, analysis, q, source, false, false
                                    ),
                                    Some(NonEscapeUse::Read { use_pc, .. }) if use_pc < call_pc
                                ))
                    }))
            {
                return None;
            }
            if argc > 1
                && !is_self_contained_expr(
                    code,
                    analysis,
                    pc + 1,
                    call_pc,
                    arg0_depth + 1,
                    Some(source),
                    false,
                )
            {
                return None;
            }
            return Some((pc, needs_eager));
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
        PerceusSource::PreMaterialized => false,
    }
}

/// TypeScript schema-aware planner (`PackedStruct`, `StructArray`, multi-param `TREE_BORROW`,
/// and zero-IC `GetPackedSlot`/`SetPackedSlot`).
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
    param_types: &[Option<SymType>; 8],
    local_types: &mut [Option<SymType>],
    spread_ranges: &[std::ops::RangeInclusive<usize>],
    tree_locals: &FxHashSet<u16>,
    state_init_obj_local: &FxHashMap<usize, u16>,
    borrow_callee_locals: &FxHashMap<u16, u8>,
    borrow_callee_closures: &FxHashMap<u16, u8>,
    plan: &mut PerceusPlan,
) {
    let code = function.code();
    let len = code.len();
    let ts_schemas = function.ts_schemas();
    let metadata = function.metadata();
    let fusible = |pc: usize| pc < len && analysis.depth[pc].is_some() && !analysis.label[pc];
    let in_spread = |pc: usize| spread_ranges.iter().any(|r| r.contains(&pc));

    // Pre-map `ArrayFrom(count)` element `Object` PCs -> `(arr_pc, Option<elem_sid>)`
    // so `[{ ... }, { ... }]` inside `StructArray` locals, returns, or `NestedArray` fields
    // automatically construct compact `PackedStruct` elements (and `c = 2` tree arrays).
    let mut array_elem_obj_info: FxHashMap<usize, usize> = FxHashMap::default();
    let mut array_elem_schema: FxHashMap<usize, u16> = FxHashMap::default();
    if no_spilled_temps {
        for (arr_pc, insn) in code.iter().enumerate() {
            let Instruction::ArrayFrom(count) = *insn else {
                continue;
            };
            if count == 0 || count > 64 || in_spread(arr_pc) {
                continue;
            }
            let Some(arr_depth) = analysis.depth[arr_pc] else {
                continue;
            };
            let Some(arr_base) = arr_depth.checked_sub(u32::from(count)) else {
                continue;
            };
            let Some(start_pc) = find_expr_start(analysis, arr_pc, arr_base) else {
                continue;
            };
            for (p, elem_insn) in code.iter().enumerate().take(arr_pc).skip(start_pc) {
                if matches!(elem_insn, Instruction::Object)
                    && let Some(d) = analysis.depth[p]
                    && d >= arr_base
                    && d < arr_depth
                {
                    array_elem_obj_info.insert(p, arr_pc);
                }
            }
            let next_pc = arr_pc + 1;
            if fusible(next_pc) {
                let elem_sid = match code[next_pc] {
                    Instruction::InitializeLocal(l)
                    | Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l) => local_types
                        .get(usize::from(l))
                        .copied()
                        .flatten()
                        .and_then(|t| match t {
                            SymType::StructArray(s) => Some(s),
                            _ => None,
                        }),
                    Instruction::Return => metadata.ts_return_hint.as_struct_array(),
                    _ => None,
                };
                if let Some(esid) = elem_sid {
                    array_elem_schema.insert(arr_pc, esid);
                }
            }
        }
    }

    // ---- A. Match plain `1..=64`-field literals -> `NewPackedStruct` ----
    let packed_park_base = temp_base + plan.sroa_reg_count + plan.reuse_park_reg_count;
    // Active enclosing packed literals: `(last_define_pc, park_end, schema_idx, tracked_mode)`.
    let mut active_packed: Vec<(usize, u32, u16, u8)> = Vec::new();
    let mut max_park_used = 0u32;

    // Map `last_define_pc` of plain object literals embedded inside `ReuseSpreadPlan`,
    // `ReuseArrayOp`, or `ReuseArrayWith` -> `(preferred_schema, parent_is_tree_packed)`,
    // and collect `InlineSpread` `Object` PCs to skip.
    let mut inline_spread_obj_pcs: FxHashSet<usize> = FxHashSet::default();
    let mut spread_child_obj_sinks: FxHashMap<usize, (Option<u16>, bool)> = FxHashMap::default();
    let mut spread_array_sinks: FxHashMap<usize, (Option<u16>, bool)> = FxHashMap::default();
    for sp in plan.reuse_spreads.values() {
        let sp_schema = match sp.candidate {
            ReuseCandidate::Param0 => param_types[0].and_then(SymType::as_struct),
            ReuseCandidate::Local(l) => local_types
                .get(usize::from(l))
                .copied()
                .flatten()
                .and_then(SymType::as_struct),
        };
        let has_mid_slow = sp.nested.iter().any(|n| {
            matches!(
                n,
                NestedFieldUpdate::ArrayWith {
                    elem_update: Some(ArrayElemUpdate::InlineSpread { .. }),
                    ..
                }
            )
        });
        let parent_tree = sp.tree_mode && !has_mid_slow;
        for nest in &sp.nested {
            match nest {
                NestedFieldUpdate::InlineSpread { inner_obj_pc, .. } => {
                    inline_spread_obj_pcs.insert(*inner_obj_pc);
                }
                NestedFieldUpdate::ArrayWith {
                    parent_key,
                    elem_update,
                    call_pc,
                    ..
                } => {
                    let elem_sid = sp_schema
                        .and_then(|sid| schema_field_slot(ts_schemas, sid, function, *parent_key))
                        .and_then(|(_, fty)| match fty {
                            TsFieldType::NestedArray(esid) => Some(esid),
                            _ => None,
                        });
                    match elem_update {
                        Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) => {
                            inline_spread_obj_pcs.insert(*elem_obj_pc);
                        }
                        None if *call_pc > 0 => {
                            spread_child_obj_sinks.insert(*call_pc - 1, (elem_sid, sp.tree_mode));
                        }
                        _ => {}
                    }
                }
                NestedFieldUpdate::ArrayOp {
                    parent_key, kind, ..
                } => {
                    let elem_sid = sp_schema
                        .and_then(|sid| schema_field_slot(ts_schemas, sid, function, *parent_key))
                        .and_then(|(_, fty)| match fty {
                            TsFieldType::NestedArray(esid) => Some(esid),
                            _ => None,
                        });
                    match *kind {
                        LinearArrayOpKind::Push { val_end_pc, .. } => {
                            spread_child_obj_sinks.insert(val_end_pc, (elem_sid, sp.tree_mode));
                        }
                        LinearArrayOpKind::Insert { end_pc, .. } if end_pc > 0 => {
                            spread_child_obj_sinks.insert(end_pc - 1, (elem_sid, sp.tree_mode));
                        }
                        _ => {}
                    }
                }
                NestedFieldUpdate::LinearCall { .. } => {}
            }
        }
        for (idx, &f_pc) in sp.field_pcs.iter().enumerate() {
            if sp.nested.iter().any(|n| n.override_idx() == idx) || f_pc == 0 {
                continue;
            }
            let fty = sp_schema
                .and_then(|sid| schema_field_slot(ts_schemas, sid, function, sp.keys[idx]))
                .map(|(_, ty)| ty);
            match fty {
                Some(TsFieldType::Nested(csid) | TsFieldType::Nullable(csid)) => {
                    spread_child_obj_sinks.insert(f_pc - 1, (Some(csid), parent_tree));
                }
                Some(TsFieldType::NestedArray(esid)) => {
                    spread_array_sinks.insert(f_pc - 1, (Some(esid), parent_tree));
                }
                _ => {
                    spread_child_obj_sinks.insert(f_pc - 1, (None, parent_tree));
                    spread_array_sinks.insert(f_pc - 1, (None, parent_tree));
                }
            }
        }
    }
    for aw in plan.reuse_array_withs.values() {
        let elem_sid = match aw.candidate {
            ReuseCandidate::Param0 => match param_types[0] {
                Some(SymType::StructArray(s)) => Some(s),
                _ => None,
            },
            ReuseCandidate::Local(l) => match local_types.get(usize::from(l)).copied().flatten() {
                Some(SymType::StructArray(s)) => Some(s),
                _ => None,
            },
        };
        match &aw.elem_update {
            Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) => {
                inline_spread_obj_pcs.insert(*elem_obj_pc);
            }
            None if aw.call_pc > 0 => {
                spread_child_obj_sinks.insert(aw.call_pc - 1, (elem_sid, true));
            }
            _ => {}
        }
    }
    for aop in plan.reuse_array_ops.values() {
        let elem_sid = match aop.candidate {
            ReuseCandidate::Param0 => match param_types[0] {
                Some(SymType::StructArray(s)) => Some(s),
                _ => None,
            },
            ReuseCandidate::Local(l) => match local_types.get(usize::from(l)).copied().flatten() {
                Some(SymType::StructArray(s)) => Some(s),
                _ => None,
            },
        };
        match aop.kind {
            LinearArrayOpKind::Push { val_end_pc, .. } => {
                spread_child_obj_sinks.insert(val_end_pc, (elem_sid, true));
            }
            LinearArrayOpKind::Insert { end_pc, .. } if end_pc > 0 => {
                spread_child_obj_sinks.insert(end_pc - 1, (elem_sid, true));
            }
            _ => {}
        }
    }

    if no_spilled_temps {
        for (obj_pc, insn) in code.iter().enumerate() {
            while let Some(&(last_pc, _, _, _)) = active_packed.last() {
                if last_pc < obj_pc {
                    active_packed.pop();
                } else {
                    break;
                }
            }
            // If `obj_pc` is an `ArrayFrom` inside an active `PackedStruct` or `ReuseSpreadPlan`,
            // record its `NestedArray` schema and tree ownership!
            if let Instruction::ArrayFrom(arr_cnt) = *insn {
                if let Some(&(pref_esid, is_tree)) = spread_array_sinks.get(&obj_pc) {
                    if let Some(esid) = pref_esid {
                        array_elem_schema.insert(obj_pc, esid);
                    }
                    if is_tree {
                        plan.tree_array_pcs.insert(obj_pc);
                    }
                    if arr_cnt > 0
                        && arr_cnt <= 64
                        && let Some(arr_depth) = analysis.depth[obj_pc]
                        && let Some(arr_base) = arr_depth.checked_sub(u32::from(arr_cnt))
                        && let Some(start_pc) = find_expr_start(analysis, obj_pc, arr_base)
                    {
                        for (p, elem_insn) in code.iter().enumerate().take(obj_pc).skip(start_pc) {
                            if matches!(elem_insn, Instruction::Object)
                                && let Some(d) = analysis.depth[p]
                                && d >= arr_base
                                && d < arr_depth
                            {
                                array_elem_obj_info.insert(p, obj_pc);
                            }
                        }
                    }
                } else if !in_spread(obj_pc)
                    && fusible(obj_pc + 1)
                    && let Instruction::DefineField(parent_key) = code[obj_pc + 1]
                    && let Some(&(_, _, parent_sid, parent_mode)) = active_packed.last()
                {
                    if let Some((_, TsFieldType::NestedArray(esid))) =
                        schema_field_slot(ts_schemas, parent_sid, function, parent_key)
                    {
                        array_elem_schema.insert(obj_pc, esid);
                    }
                    if parent_mode == 2 {
                        plan.tree_array_pcs.insert(obj_pc);
                    }
                }
            }
            if !matches!(insn, Instruction::Object)
                || analysis.depth[obj_pc].is_none()
                || plan.sroa_object_pcs.contains(&obj_pc)
                || plan.reuse_literals.contains_key(&obj_pc)
                || plan.reuse_spreads.contains_key(&obj_pc)
                || inline_spread_obj_pcs.contains(&obj_pc)
            {
                continue;
            }
            let Some(fields) = scan_plain_literal_fields(function, analysis, obj_pc) else {
                continue;
            };
            let count = fields.len();
            if count == 0 || count > MAX_PACKED_FIELDS {
                continue;
            }
            let last_define_pc = fields[count - 1].0;
            let next_pc = last_define_pc + 1;

            let mut preferred_schema = None;
            let mut target_local: Option<u16> = None;
            let mut parent_is_tree_packed = false;
            let mut return_in_unique_unit = false;

            if let Some(&(pref_sid, is_tree)) = spread_child_obj_sinks.get(&last_define_pc) {
                preferred_schema = pref_sid;
                parent_is_tree_packed = is_tree;
            } else if let Some(&enclosing_arr_pc) = array_elem_obj_info.get(&obj_pc) {
                if fusible(enclosing_arr_pc + 1)
                    && let Instruction::DefineField(parent_key) = code[enclosing_arr_pc + 1]
                    && let Some(&(_, _, parent_sid, parent_mode)) = active_packed.last()
                {
                    if let Some((_, TsFieldType::NestedArray(esid))) =
                        schema_field_slot(ts_schemas, parent_sid, function, parent_key)
                    {
                        preferred_schema = Some(esid);
                    }
                    if parent_mode == 2 {
                        parent_is_tree_packed = true;
                        plan.tree_array_pcs.insert(enclosing_arr_pc);
                    }
                } else {
                    preferred_schema = array_elem_schema.get(&enclosing_arr_pc).copied();
                    if plan.tree_array_pcs.contains(&enclosing_arr_pc) {
                        parent_is_tree_packed = true;
                    }
                }
            } else if fusible(next_pc) {
                match code[next_pc] {
                    Instruction::InitializeLocal(l)
                    | Instruction::PutLocal(l)
                    | Instruction::PutLocalCheck(l) => {
                        target_local = Some(l);
                        preferred_schema = local_types
                            .get(usize::from(l))
                            .copied()
                            .flatten()
                            .and_then(SymType::as_struct_or_nullable);
                    }
                    Instruction::SetLocal(l) | Instruction::SetLocalCheck(l)
                        if fusible(next_pc + 1)
                            && matches!(code[next_pc + 1], Instruction::Drop) =>
                    {
                        target_local = Some(l);
                        preferred_schema = local_types
                            .get(usize::from(l))
                            .copied()
                            .flatten()
                            .and_then(SymType::as_struct_or_nullable);
                    }
                    Instruction::Return => {
                        preferred_schema = SymType::from_hint(metadata.ts_return_hint)
                            .and_then(SymType::as_struct_or_nullable);
                        if plan.unit_perceus_unique {
                            return_in_unique_unit = true;
                            if (plan.unit_perceus_flags
                                & oxide_core::bytecode::perceus_flags::TREE_PARAM0)
                                != 0
                            {
                                parent_is_tree_packed = true;
                            }
                        }
                    }
                    Instruction::DefineField(parent_key) => {
                        if let Some(&(_, _, parent_sid, parent_mode)) = active_packed.last() {
                            if let Some((
                                _,
                                TsFieldType::Nested(child_sid) | TsFieldType::Nullable(child_sid),
                            )) = schema_field_slot(ts_schemas, parent_sid, function, parent_key)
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

            let has_heap_children = schema_has_heap_children(ts_schemas, schema_idx);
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
            } else if parent_is_tree_packed
                && analysis.regions[obj_pc] == super::analysis::NO_REGION
            {
                if has_heap_children { 2u8 } else { 1u8 }
            } else if return_in_unique_unit
                && analysis.regions[obj_pc] == super::analysis::NO_REGION
            {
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
                && local_types.get(usize::from(l)).copied().flatten().is_none()
            {
                local_types[usize::from(l)] = Some(SymType::Struct(schema_idx));
            }
        }
    }
    plan.packed_park_reg_count = max_park_used;

    // ---- B. Promote matching `ReuseLitPlan`s -> `ReusePackedStruct` ----
    for (&obj_pc, rp) in &plan.reuse_literals {
        let preferred = match rp.candidate {
            ReuseCandidate::Param0 => metadata
                .ts_return_hint
                .as_struct()
                .or_else(|| param_types[0].and_then(SymType::as_struct)),
            ReuseCandidate::Local(l) => local_types
                .get(usize::from(l))
                .copied()
                .flatten()
                .and_then(SymType::as_struct),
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

    // ---- C. Infer nested borrowed sub-locals & multi-parameter `TREE_BORROW` ----
    if plan.unit_borrow_args != 0 {
        let allow_sub_locals = tree_locals.is_empty() && plan.owned_child_init_pcs.is_empty();
        let mut all_borrowed_tree_safe = true;
        let mut saw_nested_param = plan.declared_ownership == DeclaredOwnership::TreeBorrow;
        let mut clear_subs: Vec<u16> = Vec::new();
        let mut accepted_subs: Vec<(u16, Option<SymType>)> = Vec::new();
        let mut rejected_subs: Vec<u16> = Vec::new();
        let mut pending_local_types: Vec<(u16, SymType)> = Vec::new();
        let mut extra_borrow_calls: Vec<(usize, u8, PerceusSource)> = Vec::new();
        let mut extra_method_borrow_calls: Vec<(usize, u8, PerceusSource)> = Vec::new();
        let mut extra_clear_drops: Vec<usize> = Vec::new();
        let mut extra_escape_reads: Vec<(usize, Option<u32>, bool)> = Vec::new();

        for (arg_idx, &param_type) in param_types.iter().enumerate().take(8usize) {
            if (plan.unit_borrow_args & (1u8 << arg_idx)) == 0 {
                continue;
            }
            if param_type.is_some_and(|ty| ty.is_heap_tree(ts_schemas)) {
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
                        if !matches!(
                            code[use_pc],
                            Instruction::GetField(_) | Instruction::GetArrayEl
                        ) {
                            continue;
                        }
                        let chain = plan_tree_read_chain(
                            function,
                            analysis,
                            param_type,
                            use_pc,
                            no_spilled_temps,
                            allow_sub_locals,
                            borrow_callee_locals,
                            borrow_callee_closures,
                        );
                        extra_clear_drops.extend(chain.clear_drops);
                        match chain.outcome {
                            TreeReadOutcome::ZeroEscape => {}
                            TreeReadOutcome::BorrowCall {
                                call_pc,
                                arg_idx: arg_k,
                                is_method,
                                term_pc,
                                field_key,
                                may_be_object,
                            } => {
                                if !is_method
                                    && can_merge_borrow_call(
                                        plan,
                                        call_pc,
                                        arg_k,
                                        PerceusSource::PreMaterialized,
                                    )
                                    && !extra_borrow_calls
                                        .iter()
                                        .any(|&(c, k, _)| c == call_pc && k == arg_k)
                                {
                                    if param_type.is_some() {
                                        saw_nested_param = true;
                                    }
                                    extra_borrow_calls.push((
                                        call_pc,
                                        arg_k,
                                        PerceusSource::PreMaterialized,
                                    ));
                                } else if is_method
                                    && can_merge_method_borrow_call(plan, call_pc, arg_k)
                                    && !extra_method_borrow_calls
                                        .iter()
                                        .any(|&(c, k, _)| c == call_pc && k == arg_k)
                                {
                                    if param_type.is_some() {
                                        saw_nested_param = true;
                                    }
                                    extra_method_borrow_calls.push((
                                        call_pc,
                                        arg_k,
                                        PerceusSource::PreMaterialized,
                                    ));
                                } else {
                                    extra_escape_reads.push((term_pc, field_key, may_be_object));
                                }
                            }
                            TreeReadOutcome::SubLocal {
                                local: sub,
                                sub_sym,
                                fallback_term_pc,
                                fallback_key,
                                fallback_may_be_object,
                            } => {
                                if allow_sub_locals
                                    && let Some(pos) =
                                        accepted_subs.iter().position(|&(s, _)| s == sub)
                                {
                                    if accepted_subs[pos].1 != sub_sym {
                                        accepted_subs[pos].1 = None;
                                        pending_local_types.retain(|&(s, _)| s != sub);
                                        if verify_borrowed_sub_local(
                                            function,
                                            analysis,
                                            liveness,
                                            captured_locals,
                                            window_locals,
                                            no_spilled_temps,
                                            coalesced_slot_of,
                                            local_writes,
                                            borrow_callee_locals,
                                            borrow_callee_closures,
                                            plan,
                                            &[],
                                            &[],
                                            sub,
                                            None,
                                            true,
                                            2,
                                        )
                                        .is_none()
                                        {
                                            all_borrowed_tree_safe = false;
                                            break;
                                        }
                                    }
                                } else if allow_sub_locals
                                    && !rejected_subs.contains(&sub)
                                    && local_writes.get(usize::from(sub)).copied() == Some(1)
                                    && let Some(res) = verify_borrowed_sub_local(
                                        function,
                                        analysis,
                                        liveness,
                                        captured_locals,
                                        window_locals,
                                        no_spilled_temps,
                                        coalesced_slot_of,
                                        local_writes,
                                        borrow_callee_locals,
                                        borrow_callee_closures,
                                        plan,
                                        &extra_borrow_calls,
                                        &extra_method_borrow_calls,
                                        sub,
                                        sub_sym,
                                        fallback_may_be_object,
                                        2,
                                    )
                                {
                                    accepted_subs.push((sub, sub_sym));
                                    if param_type.is_some() {
                                        saw_nested_param = true;
                                    }
                                    if let Some(st) = sub_sym {
                                        pending_local_types.push((sub, st));
                                    }
                                    pending_local_types.extend(res.typed_subs);
                                    extra_borrow_calls.extend(res.sub_calls);
                                    extra_method_borrow_calls.extend(res.sub_method_calls);
                                    extra_clear_drops.extend(res.clear_drops);
                                    extra_escape_reads.extend(res.escape_reads);
                                    for sl in res.found_subs {
                                        if !clear_subs.contains(&sl) {
                                            clear_subs.push(sl);
                                        }
                                    }
                                } else {
                                    if !rejected_subs.contains(&sub) {
                                        rejected_subs.push(sub);
                                    }
                                    extra_escape_reads.push((
                                        fallback_term_pc,
                                        fallback_key,
                                        fallback_may_be_object,
                                    ));
                                }
                            }
                            TreeReadOutcome::EscapeAfterRead {
                                term_pc,
                                field_key,
                                may_be_object,
                            } => {
                                extra_escape_reads.push((term_pc, field_key, may_be_object));
                            }
                        }
                    }
                    NonEscapeUse::Destructure { .. } => {
                        all_borrowed_tree_safe = false;
                        break;
                    }
                    NonEscapeUse::BorrowCall { .. } | NonEscapeUse::BorrowMethodCall { .. } => {}
                }
            }
            if !all_borrowed_tree_safe {
                break;
            }
        }

        let has_inferred_subtree_escape = plan.declared_ownership != DeclaredOwnership::TreeBorrow
            && extra_escape_reads
                .iter()
                .any(|&(_, _, may_be_object)| may_be_object);
        if all_borrowed_tree_safe && saw_nested_param && !has_inferred_subtree_escape {
            plan.unit_perceus_flags |= oxide_core::bytecode::perceus_flags::TREE_BORROW;
            for (sl, st) in pending_local_types {
                if let Some(slot) = local_types.get_mut(usize::from(sl))
                    && slot.is_none()
                {
                    *slot = Some(st);
                }
            }
            for sub in clear_subs {
                if !plan.clear_borrowed_before_return.contains(&sub) {
                    plan.clear_borrowed_before_return.push(sub);
                }
            }
            for d_pc in extra_clear_drops {
                plan.clear_temp_at_drop.insert(d_pc);
            }
            for (call_pc, arg_k, src) in extra_borrow_calls {
                merge_borrow_call(plan, call_pc, arg_k, src);
            }
            for (call_pc, arg_k, src) in extra_method_borrow_calls {
                merge_method_borrow_call(plan, call_pc, arg_k, src);
            }
            for (term_pc, field_key, may_be_object) in extra_escape_reads {
                if plan.escape_after_read_pcs.insert(term_pc) {
                    plan.escape_read_warnings
                        .push((term_pc, field_key, may_be_object));
                }
            }
        }
    }

    // ---- D. Forward symbolic schema propagation -> `GetPackedSlot` & `SetPackedSlot` ----
    let resolve_packed_get = |recv: Option<SymType>,
                              key_const: u32|
     -> (Option<(u8, bool)>, Option<SymType>) {
        match recv {
            Some(SymType::Struct(sid) | SymType::NullableStruct(sid)) => {
                if let Some((slot, ty)) = schema_field_slot(ts_schemas, sid, function, key_const) {
                    (
                        Some((slot, ty.is_primitive())),
                        SymType::from_field_type(ty),
                    )
                } else {
                    (None, None)
                }
            }
            Some(SymType::StructUnion { ids, len }) => {
                let mut first_slot: Option<u8> = None;
                let mut all_prim = true;
                let mut common_next: Option<Option<SymType>> = None;
                for &sid in &ids[..usize::from(len).min(ids.len())] {
                    if let Some((slot, ty)) =
                        schema_field_slot(ts_schemas, sid, function, key_const)
                    {
                        if first_slot.is_none() {
                            first_slot = Some(slot);
                        }
                        if !ty.is_primitive() {
                            all_prim = false;
                        }
                        let ns = SymType::from_field_type(ty);
                        match common_next {
                            None => common_next = Some(ns),
                            Some(prev) if prev != ns => common_next = Some(None),
                            Some(_) => {}
                        }
                    }
                }
                if let Some(slot) = first_slot {
                    (Some((slot, all_prim)), common_next.flatten())
                } else {
                    (None, None)
                }
            }
            Some(SymType::StructArray(_) | SymType::PrimitiveArray | SymType::Array)
                if const_string(function, key_const)
                    .is_some_and(|s| js_str_eq_str(s, "length")) =>
            {
                (Some((0x7f, true)), None)
            }
            _ => (None, None),
        }
    };

    let mut sym_stack: Vec<Option<SymType>> = Vec::with_capacity(analysis.max_depth as usize + 4);
    for (pc, insn) in code.iter().enumerate() {
        let Some(depth) = analysis.depth[pc] else {
            sym_stack.clear();
            continue;
        };
        let depth = depth as usize;
        if analysis.label[pc] {
            sym_stack.clear();
            sym_stack.resize(depth, None);
        } else {
            sym_stack.resize(depth, None);
        }

        match *insn {
            Instruction::GetArg(a) => {
                sym_stack.push(param_types.get(usize::from(a)).copied().flatten());
            }
            Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                sym_stack.push(local_types.get(usize::from(l)).copied().flatten());
            }
            Instruction::Dup => {
                let top = sym_stack.last().copied().flatten();
                sym_stack.push(top);
            }
            Instruction::ToObject => {}
            Instruction::Object => {
                sym_stack.push(
                    plan.packed_literals
                        .get(&pc)
                        .map(|p| SymType::Struct(p.schema_idx)),
                );
            }
            Instruction::GetField(key_const) => {
                let recv = sym_stack.pop().flatten();
                let (slot_info, next_sym) = resolve_packed_get(recv, key_const);
                if let Some(info) = slot_info {
                    plan.packed_get_slots.insert(pc, info);
                }
                sym_stack.push(next_sym);
            }
            Instruction::GetField2(key_const) => {
                let recv = sym_stack.last().copied().flatten();
                let (slot_info, next_sym) = resolve_packed_get(recv, key_const);
                if let Some(info) = slot_info {
                    plan.packed_get_slots.insert(pc, info);
                }
                sym_stack.push(next_sym);
            }
            Instruction::GetArrayEl => {
                let _idx = sym_stack.pop();
                let recv = sym_stack.pop().flatten();
                let elem_sym = match recv {
                    Some(SymType::StructArray(esid)) => Some(SymType::Struct(esid)),
                    _ => None,
                };
                sym_stack.push(elem_sym);
            }
            Instruction::PutField(key_const) => {
                let _val = sym_stack.pop();
                let recv = sym_stack.pop().flatten();
                if let Some(sid) = recv.and_then(SymType::as_struct_or_nullable)
                    && let Some((slot, _)) = schema_field_slot(ts_schemas, sid, function, key_const)
                {
                    plan.packed_set_slots.insert(pc, slot);
                }
            }
            _ => {
                let (popped, pushed) = insn.stack_effect();
                let new_len = sym_stack.len().saturating_sub(popped);
                sym_stack.truncate(new_len);
                for _ in 0..pushed {
                    sym_stack.push(None);
                }
            }
        }
    }
}

struct BorrowedSubResult {
    found_subs: Vec<u16>,
    sub_calls: Vec<(usize, u8, PerceusSource)>,
    sub_method_calls: Vec<(usize, u8, PerceusSource)>,
    typed_subs: Vec<(u16, SymType)>,
    clear_drops: Vec<usize>,
    escape_reads: Vec<(usize, Option<u32>, bool)>,
}

#[allow(clippy::too_many_arguments)]
fn verify_borrowed_sub_local(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_locals: &[bool],
    window_locals: u32,
    no_spilled_temps: bool,
    coalesced_slot_of: &[u16],
    local_writes: &[u32],
    borrow_callee_locals: &FxHashMap<u16, u8>,
    borrow_callee_closures: &FxHashMap<u16, u8>,
    plan: &PerceusPlan,
    existing_calls: &[(usize, u8, PerceusSource)],
    existing_method_calls: &[(usize, u8, PerceusSource)],
    sub: u16,
    sub_sym: Option<SymType>,
    sub_may_be_object: bool,
    depth_left: u8,
) -> Option<BorrowedSubResult> {
    let code = function.code();
    let len = code.len();
    let sub_idx = usize::from(sub);
    let &phys_slot = coalesced_slot_of.get(sub_idx)?;
    let no_tracked_alias = !plan
        .tracked_locals
        .iter()
        .any(|&tl| coalesced_slot_of.get(usize::from(tl)) == Some(&phys_slot));
    let phys_ok = u32::from(phys_slot) < window_locals && no_tracked_alias;
    if captured_locals.get(sub_idx).copied().unwrap_or(true)
        || !phys_ok
        || plan.tracked_locals.contains(&sub)
        || (0..len).any(|k| analysis.depth[k].is_some() && liveness.is_local_catch_live(k, sub))
    {
        return None;
    }

    let mut res = BorrowedSubResult {
        found_subs: vec![sub],
        sub_calls: Vec::new(),
        sub_method_calls: Vec::new(),
        typed_subs: Vec::new(),
        clear_drops: Vec::new(),
        escape_reads: Vec::new(),
    };
    let mut nested_accepted: Vec<(u16, Option<SymType>)> = Vec::new();
    let mut nested_rejected: Vec<u16> = Vec::new();

    for k in 0..len {
        if analysis.depth[k].is_none() {
            continue;
        }
        let (Instruction::GetLocal(l) | Instruction::GetLocalCheck(l)) = code[k] else {
            continue;
        };
        if l != sub {
            continue;
        }
        let use_kind =
            classify_non_escaping_use(code, analysis, k, PerceusSource::Local(sub), false, true)?;
        match use_kind {
            NonEscapeUse::Read { use_pc, .. } => {
                if matches!(code[use_pc], Instruction::Drop) {
                    res.clear_drops.push(use_pc);
                    continue;
                }
                if !matches!(
                    code[use_pc],
                    Instruction::GetField(_) | Instruction::GetArrayEl
                ) {
                    continue;
                }
                let chain = plan_tree_read_chain(
                    function,
                    analysis,
                    sub_sym,
                    use_pc,
                    no_spilled_temps,
                    depth_left > 0,
                    borrow_callee_locals,
                    borrow_callee_closures,
                );
                res.clear_drops.extend(chain.clear_drops);
                match chain.outcome {
                    TreeReadOutcome::ZeroEscape => {}
                    TreeReadOutcome::BorrowCall {
                        call_pc,
                        arg_idx: arg_k,
                        is_method,
                        term_pc,
                        field_key,
                        may_be_object,
                    } => {
                        if !is_method
                            && can_merge_borrow_call(
                                plan,
                                call_pc,
                                arg_k,
                                PerceusSource::PreMaterialized,
                            )
                            && !existing_calls
                                .iter()
                                .chain(res.sub_calls.iter())
                                .any(|&(c, ak, _)| c == call_pc && ak == arg_k)
                        {
                            res.sub_calls
                                .push((call_pc, arg_k, PerceusSource::PreMaterialized));
                        } else if is_method
                            && can_merge_method_borrow_call(plan, call_pc, arg_k)
                            && !existing_method_calls
                                .iter()
                                .chain(res.sub_method_calls.iter())
                                .any(|&(c, ak, _)| c == call_pc && ak == arg_k)
                        {
                            res.sub_method_calls.push((
                                call_pc,
                                arg_k,
                                PerceusSource::PreMaterialized,
                            ));
                        } else {
                            res.escape_reads.push((term_pc, field_key, may_be_object));
                        }
                    }
                    TreeReadOutcome::SubLocal {
                        local: sub2,
                        sub_sym: sub2_sym,
                        fallback_term_pc,
                        fallback_key,
                        fallback_may_be_object,
                    } => {
                        let mut combined_calls = existing_calls.to_vec();
                        combined_calls.extend_from_slice(&res.sub_calls);
                        let mut combined_method_calls = existing_method_calls.to_vec();
                        combined_method_calls.extend_from_slice(&res.sub_method_calls);
                        if let Some(pos) = nested_accepted.iter().position(|&(s, _)| s == sub2) {
                            if nested_accepted[pos].1 != sub2_sym {
                                nested_accepted[pos].1 = None;
                                res.typed_subs.retain(|&(s, _)| s != sub2);
                                verify_borrowed_sub_local(
                                    function,
                                    analysis,
                                    liveness,
                                    captured_locals,
                                    window_locals,
                                    no_spilled_temps,
                                    coalesced_slot_of,
                                    local_writes,
                                    borrow_callee_locals,
                                    borrow_callee_closures,
                                    plan,
                                    &[],
                                    &[],
                                    sub2,
                                    None,
                                    true,
                                    depth_left.saturating_sub(1),
                                )?;
                            }
                        } else if depth_left > 0
                            && !nested_rejected.contains(&sub2)
                            && local_writes.get(usize::from(sub2)).copied() == Some(1)
                            && let Some(nested) = verify_borrowed_sub_local(
                                function,
                                analysis,
                                liveness,
                                captured_locals,
                                window_locals,
                                no_spilled_temps,
                                coalesced_slot_of,
                                local_writes,
                                borrow_callee_locals,
                                borrow_callee_closures,
                                plan,
                                &combined_calls,
                                &combined_method_calls,
                                sub2,
                                sub2_sym,
                                fallback_may_be_object,
                                depth_left - 1,
                            )
                        {
                            nested_accepted.push((sub2, sub2_sym));
                            if let Some(st) = sub2_sym {
                                res.typed_subs.push((sub2, st));
                            }
                            res.typed_subs.extend(nested.typed_subs);
                            for nsl in nested.found_subs {
                                if !res.found_subs.contains(&nsl) {
                                    res.found_subs.push(nsl);
                                }
                            }
                            res.sub_calls.extend(nested.sub_calls);
                            res.sub_method_calls.extend(nested.sub_method_calls);
                            res.clear_drops.extend(nested.clear_drops);
                            res.escape_reads.extend(nested.escape_reads);
                        } else {
                            if !nested_rejected.contains(&sub2) {
                                nested_rejected.push(sub2);
                            }
                            res.escape_reads.push((
                                fallback_term_pc,
                                fallback_key,
                                fallback_may_be_object,
                            ));
                        }
                    }
                    TreeReadOutcome::EscapeAfterRead {
                        term_pc,
                        field_key,
                        may_be_object,
                    } => {
                        res.escape_reads.push((term_pc, field_key, may_be_object));
                    }
                }
            }
            NonEscapeUse::BorrowCall {
                call_pc,
                arg_idx: call_arg,
                eager_get_pc: None,
            } => {
                let Instruction::Call(argc) = code[call_pc] else {
                    return None;
                };
                if sub_may_be_object
                    && !known_callee_borrows_arg(
                        code,
                        analysis,
                        call_pc,
                        argc,
                        call_arg,
                        borrow_callee_locals,
                        borrow_callee_closures,
                    )
                {
                    return None;
                }
                let src = PerceusSource::Local(sub);
                if can_merge_borrow_call(plan, call_pc, call_arg, src)
                    && !existing_calls
                        .iter()
                        .chain(res.sub_calls.iter())
                        .any(|&(c, ak, _)| c == call_pc && ak == call_arg)
                {
                    res.sub_calls.push((call_pc, call_arg, src));
                } else {
                    return None;
                }
            }
            NonEscapeUse::BorrowMethodCall {
                call_pc,
                arg_idx: call_arg,
            } => {
                if sub_may_be_object {
                    return None;
                }
                let src = PerceusSource::Local(sub);
                if can_merge_method_borrow_call(plan, call_pc, call_arg)
                    && !existing_method_calls
                        .iter()
                        .chain(res.sub_method_calls.iter())
                        .any(|&(c, ak, _)| c == call_pc && ak == call_arg)
                {
                    res.sub_method_calls.push((call_pc, call_arg, src));
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }

    Some(res)
}

/// Emits compile-time Perceus / `PackedStruct` fallback warnings (`emit_warn`),
/// per-function summary lines (`emit_report`), and a structured [`PerceusFunctionReport`] (`E1`).
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_perceus_diagnostics(
    function: &UnlinkedFunction,
    inferred_name: Option<&JsString>,
    is_root: bool,
    analysis: &Analysis,
    liveness: &Liveness,
    captured_arguments: &[bool],
    no_spilled_temps: bool,
    plan: &PerceusPlan,
    emit_warn: bool,
    emit_report: bool,
    out: &mut Vec<String>,
) -> PerceusFunctionReport {
    let filename = function
        .debug()
        .map_or_else(|| "<input>".to_owned(), |d| d.filename.to_utf8_lossy());
    let locate_pc = |pc: Option<usize>| -> (u32, u32) {
        function
            .debug()
            .and_then(|d| d.pc2line.as_ref())
            .and_then(|tbl| tbl.lookup(pc.map(|p| p as u32)).one_based())
            .unwrap_or((1, 1))
    };
    let span_of = |pc: Option<usize>| -> PerceusReportSpan {
        let (line, column) = locate_pc(pc);
        PerceusReportSpan { line, column }
    };
    let mut issues: Vec<PerceusFallbackIssue> = Vec::new();
    let mut record_issue = |kind: PerceusIssueKind,
                            pc: Option<usize>,
                            fn_label: &str,
                            msg: String,
                            out: &mut Vec<String>| {
        let span = span_of(pc);
        if emit_warn {
            out.push(format!(
                "perceus-warn: {filename}:{}:{}: [{fn_label}] {msg}",
                span.line, span.column
            ));
        }
        issues.push(PerceusFallbackIssue {
            kind,
            span,
            message: msg,
        });
    };

    if emit_warn && is_root {
        for (iface_name, line, col, count) in function.ts_oversized() {
            out.push(format!(
                "perceus-warn: {filename}:{line}:{col}: interface '{iface_name}' has {count} fields (> {MAX_PACKED_FIELDS}); PackedStruct disabled for this type"
            ));
        }
    }

    let metadata = function.metadata();
    let code = function.code();
    let ts_schemas = function.ts_schemas();
    let fn_label = function
        .func_name()
        .filter(|n| !n.is_empty())
        .or(inferred_name)
        .map_or_else(
            || {
                if is_root {
                    "<top-level>".to_owned()
                } else {
                    "<anonymous>".to_owned()
                }
            },
            |s| s.to_utf8_lossy(),
        );

    let has_ts_annotations = plan.declared_ownership != DeclaredOwnership::Inferred
        || (!ts_schemas.is_empty()
            && ((0..usize::from(metadata.argument_count).min(8))
                .any(|i| SymType::from_hint(metadata.ts_param_hints[i]).is_some())
                || SymType::from_hint(metadata.ts_return_hint).is_some()
                || function
                    .local_definitions()
                    .iter()
                    .any(|d| SymType::from_hint(d.ts_hint).is_some())));

    if has_ts_annotations {
        if !no_spilled_temps {
            record_issue(
                PerceusIssueKind::FrameLimitExceeded,
                None,
                &fn_label,
                "operand stack spills past 256-register window; Perceus and PackedStruct disabled"
                    .to_owned(),
                out,
            );
        } else if liveness.is_empty() && (metadata.local_count > 0 || metadata.argument_count > 0) {
            record_issue(
                PerceusIssueKind::FrameLimitExceeded,
                None,
                &fn_label,
                "liveness table exceeded limit; Perceus and PackedStruct disabled".to_owned(),
                out,
            );
        }
    }

    let mut planned_inner_spread_objs: FxHashSet<usize> = FxHashSet::default();
    let mut planned_array_op_pcs: FxHashSet<usize> = FxHashSet::default();
    let mut planned_push_array_objs: FxHashSet<usize> = FxHashSet::default();
    let mut total_array_ops = 0usize;
    for sp in plan.reuse_spreads.values() {
        for n in &sp.nested {
            match n {
                NestedFieldUpdate::InlineSpread { inner_obj_pc, .. } => {
                    planned_inner_spread_objs.insert(*inner_obj_pc);
                }
                NestedFieldUpdate::ArrayWith {
                    elem_update,
                    call_pc,
                    ..
                } => {
                    total_array_ops += 1;
                    planned_array_op_pcs.insert(*call_pc);
                    if let Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) = elem_update {
                        planned_inner_spread_objs.insert(*elem_obj_pc);
                    }
                }
                NestedFieldUpdate::ArrayOp { start_pc, kind, .. } => {
                    total_array_ops += 1;
                    if matches!(*kind, LinearArrayOpKind::Push { .. }) {
                        planned_push_array_objs.insert(*start_pc);
                    }
                    for op_pc in *start_pc..=kind.end_pc() {
                        planned_array_op_pcs.insert(op_pc);
                    }
                }
                NestedFieldUpdate::LinearCall { .. } => {}
            }
        }
    }
    for aw in plan.reuse_array_withs.values() {
        total_array_ops += 1;
        planned_array_op_pcs.insert(aw.call_pc);
        if let Some(ArrayElemUpdate::InlineSpread { elem_obj_pc, .. }) = &aw.elem_update {
            planned_inner_spread_objs.insert(*elem_obj_pc);
        }
    }
    for (&start_pc, aop) in &plan.reuse_array_ops {
        total_array_ops += 1;
        if matches!(aop.kind, LinearArrayOpKind::Push { .. }) {
            planned_push_array_objs.insert(start_pc);
        }
        for op_pc in start_pc..=aop.end_pc() {
            planned_array_op_pcs.insert(op_pc);
        }
    }

    let tree_p0 = (plan.unit_perceus_flags & oxide_core::bytecode::perceus_flags::TREE_PARAM0) != 0;
    let tree_b = (plan.unit_perceus_flags & oxide_core::bytecode::perceus_flags::TREE_BORROW) != 0;

    if !is_root
        && (!ts_schemas.is_empty() || plan.declared_ownership != DeclaredOwnership::Inferred)
    {
        let arg_defs = function.argument_definitions();
        for arg_i in 0..usize::from(metadata.argument_count).min(8) {
            let psym = SymType::from_hint(metadata.ts_param_hints[arg_i]);
            if psym.is_none()
                && !(arg_i == 0 && plan.declared_ownership != DeclaredOwnership::Inferred)
            {
                continue;
            }
            let arg_name = arg_defs
                .get(arg_i)
                .and_then(|d| d.name.as_ref())
                .map_or_else(|| format!("arg{arg_i}"), |s| s.to_utf8_lossy());
            let is_unique_p0 = arg_i == 0 && plan.unit_perceus_unique;
            let is_borrowed = (plan.unit_borrow_args & (1u8 << arg_i)) != 0;
            if !is_unique_p0 && !is_borrowed {
                let first_use = (0..code.len()).find(|&pc| {
                    analysis.depth[pc].is_some()
                        && matches!(
                            code[pc],
                            Instruction::GetArg(a) | Instruction::PutArg(a) | Instruction::SetArg(a)
                                if usize::from(a) == arg_i
                        )
                });
                let reason = if captured_arguments.get(arg_i).copied().unwrap_or(false) {
                    "captured by closure"
                } else {
                    "escapes or is used outside Perceus reuse/borrow"
                };
                record_issue(
                    PerceusIssueKind::ParameterEscape,
                    first_use,
                    &fn_label,
                    format!("struct parameter '{arg_name}' {reason}; causes RC saturation"),
                    out,
                );
            } else if is_unique_p0
                && (!plan.escape_param0_at_get_arg.is_empty()
                    || (plan.move_param0_to_local.is_some()
                        && !plan.escape_local_at_get.is_empty()))
            {
                let esc_pc = plan
                    .escape_param0_at_get_arg
                    .iter()
                    .chain(plan.escape_local_at_get.iter())
                    .copied()
                    .min();
                record_issue(
                    PerceusIssueKind::ParameterEscape,
                    esc_pc,
                    &fn_label,
                    format!(
                        "struct parameter '{arg_name}' escapes via EscapeReg before reuse; causes RC saturation"
                    ),
                    out,
                );
            } else if is_borrowed
                && (psym.is_some_and(|ty| ty.is_heap_tree(ts_schemas))
                    || (arg_i == 0 && plan.declared_ownership == DeclaredOwnership::TreeBorrow))
                && !tree_b
            {
                record_issue(
                    PerceusIssueKind::TreeBorrowDisqualified,
                    None,
                    &fn_label,
                    format!(
                        "nested struct parameter '{arg_name}' is not TREE_BORROW-safe (untyped child access or destructuring); child RC may saturate"
                    ),
                    out,
                );
            }
        }
    }

    // Layer 3.2 (`E13.2` / `PUI801` / `I8`): warn whenever `EscapeReg` was inserted
    // on a potentially non-primitive/object subtree read!
    let mut subtree_object_escapes = 0usize;
    for &(read_pc, field_key, may_be_object) in &plan.escape_read_warnings {
        if may_be_object {
            subtree_object_escapes += 1;
            let prop_desc = field_key
                .and_then(|k| const_string(function, k))
                .map_or_else(
                    || "element".to_owned(),
                    |s| format!("field '{}'", s.to_utf8_lossy()),
                );
            record_issue(
                PerceusIssueKind::SubtreeEscape,
                Some(read_pc),
                &fn_label,
                format!(
                    "tree read of {prop_desc} escapes as a value (EscapeReg inserted); child subtree marked shared"
                ),
                out,
            );
        }
    }

    let spread_range_touches_linear_heap = |start_pc: usize, end_pc: usize| -> bool {
        let local_defs = function.local_definitions();
        let mut p = start_pc;
        while p < end_pc {
            match code[p] {
                Instruction::GetArg(a) => {
                    let ai = usize::from(a);
                    let hint = if ai < 8 {
                        metadata.ts_param_hints[ai]
                    } else {
                        TsTypeHint::Unknown
                    };
                    if hint == TsTypeHint::Shared {
                        p += 1;
                        continue;
                    }
                    let mut cur_sym = SymType::from_hint(hint);
                    let is_linear_p0 =
                        ai == 0 && plan.declared_ownership != DeclaredOwnership::Inferred;
                    if cur_sym.is_none() && !is_linear_p0 {
                        p += 1;
                        continue;
                    }
                    let mut crossed_shared = false;
                    let mut q = p + 1;
                    while q < end_pc {
                        if let Instruction::GetField(fk) = code[q] {
                            let (safe_prim, nop_prim, is_sh, ns) =
                                resolve_tree_field_step(function, cur_sym, fk);
                            if is_sh || safe_prim || nop_prim {
                                crossed_shared = true;
                                break;
                            }
                            cur_sym = ns;
                            q += 1;
                        } else {
                            break;
                        }
                    }
                    if !crossed_shared {
                        return true;
                    }
                    p = q;
                    continue;
                }
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) => {
                    if let Some(ld) = local_defs.get(usize::from(l))
                        && SymType::from_hint(ld.ts_hint).is_some()
                    {
                        return true;
                    }
                }
                _ => {}
            }
            p += 1;
        }
        false
    };

    let mut fallback_obj = 0usize;
    let mut fallback_spread = 0usize;
    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::Object) {
            if plan.sroa_object_pcs.contains(&pc)
                || plan.reuse_literals.contains_key(&pc)
                || plan.reuse_spreads.contains_key(&pc)
                || plan.packed_literals.contains_key(&pc)
                || planned_inner_spread_objs.contains(&pc)
            {
                continue;
            }
            let base = analysis.depth[pc].unwrap_or(0);
            let mut spread_end_pc = None;
            for (next, n_insn) in code.iter().enumerate().skip(pc + 1) {
                let Some(d) = analysis.depth[next] else {
                    break;
                };
                if d <= base {
                    break;
                }
                if d == base + 2 && matches!(n_insn, Instruction::CopyDataProperties) {
                    spread_end_pc = Some(next);
                    break;
                }
                let (popped, _) = n_insn.stack_effect();
                if popped as u32 >= d - base
                    && !matches!(
                        n_insn,
                        Instruction::DefineField(_)
                            | Instruction::DefineFieldComputed
                            | Instruction::DefineMethod { .. }
                            | Instruction::DefineMethodComputed { .. }
                            | Instruction::SetProto
                            | Instruction::CopyDataProperties
                            | Instruction::CopyDataPropertiesExcluded { .. }
                    )
                {
                    break;
                }
            }
            if let Some(sp_end) = spread_end_pc {
                if spread_range_touches_linear_heap(pc + 1, sp_end) {
                    fallback_spread += 1;
                    record_issue(
                        PerceusIssueKind::SpreadCopyFallback,
                        Some(pc),
                        &fn_label,
                        "object spread falls back to NewObject + CopyData".to_owned(),
                        out,
                    );
                }
            } else {
                fallback_obj += 1;
                if has_ts_annotations {
                    let reason = match scan_plain_literal_fields(function, analysis, pc) {
                        None => "non-plain object literal or >64 fields",
                        Some(fields) if fields.len() > MAX_PACKED_FIELDS => ">64 fields",
                        Some(_) => {
                            "no matching TypeScript interface schema (check field names/order)"
                        }
                    };
                    record_issue(
                        PerceusIssueKind::ObjectAllocFallback,
                        Some(pc),
                        &fn_label,
                        format!("object literal falls back to NewObject ({reason})"),
                        out,
                    );
                }
            }
        } else if has_ts_annotations
            && matches!(insn, Instruction::CallMethod(2 | 3))
            && !planned_array_op_pcs.contains(&pc)
        {
            let argc = match *insn {
                Instruction::CallMethod(n) => u32::from(n),
                _ => 2,
            };
            let base = analysis.depth[pc].unwrap_or(0);
            if base >= argc + 2
                && let Some(start_pc) = find_expr_start(analysis, pc, base - argc - 1)
                && start_pc > 0
                && let Instruction::GetField2(m) = code[start_pc]
                && let Some(mname) = const_string(function, m)
                && (js_str_eq_str(mname, "with") || js_str_eq_str(mname, "toSpliced"))
                && spread_range_touches_linear_heap(start_pc.saturating_sub(4), start_pc)
            {
                record_issue(
                    PerceusIssueKind::ArrayCopyFallback,
                    Some(pc),
                    &fn_label,
                    format!(
                        "array .{}() falls back to copy allocation",
                        mname.to_utf8_lossy()
                    ),
                    out,
                );
            }
        } else if has_ts_annotations
            && matches!(insn, Instruction::ArrayFrom(0))
            && !planned_push_array_objs.contains(&pc)
            && pc + 1 < code.len()
            && analysis.depth[pc + 1].is_some()
            && !analysis.label[pc + 1]
            && matches!(code[pc + 1], Instruction::PushI32(0))
            && let Some(append_pc) =
                (pc + 2..code.len().min(pc + 16)).find(|&q| matches!(code[q], Instruction::Append))
            && spread_range_touches_linear_heap(pc + 2, append_pc)
        {
            record_issue(
                PerceusIssueKind::ArrayCopyFallback,
                Some(pc),
                &fn_label,
                "array spread [...arr, ...] falls back to copy allocation".to_owned(),
                out,
            );
        }
    }

    match plan.declared_ownership {
        DeclaredOwnership::Inferred => {}
        DeclaredOwnership::TreeUniqueInOut => {
            if !(plan.unit_perceus_unique && tree_p0) {
                record_issue(
                    PerceusIssueKind::DeclaredOwnershipNotGranted,
                    None,
                    &fn_label,
                    format!(
                        "declared tree-unique ownership was not granted (got unique={} tree={})",
                        plan.unit_perceus_unique, tree_p0
                    ),
                    out,
                );
            }
        }
        DeclaredOwnership::TreeBorrow => {
            if !((plan.unit_borrow_args & 1) != 0 && tree_b) {
                record_issue(
                    PerceusIssueKind::DeclaredOwnershipNotGranted,
                    None,
                    &fn_label,
                    format!(
                        "declared tree-borrow ownership was not granted (got borrow=0x{:02x} tree={})",
                        plan.unit_borrow_args, tree_b
                    ),
                    out,
                );
            }
        }
    }

    if emit_report
        && (!is_root
            || !plan.packed_literals.is_empty()
            || !plan.reuse_spreads.is_empty()
            || fallback_spread > 0)
    {
        let (line, col) = locate_pc(None);
        out.push(format!(
            "perceus-report: {filename}:{line}:{col}: fn {fn_label} | unique={}(tree={}) borrow=0x{:02x}(tree={}) | packed_new={} packed_reuse={} reuse_lit={} reuse_spread={} array_with={} sroa={} calls={} fallback_obj={} fallback_spread={}",
            plan.unit_perceus_unique,
            tree_p0,
            plan.unit_borrow_args,
            tree_b,
            plan.packed_literals.len(),
            plan.reuse_packed_schemas.len(),
            plan.reuse_literals.len(),
            plan.reuse_spreads.len() + planned_inner_spread_objs.len(),
            total_array_ops,
            plan.sroa_object_pcs.len(),
            plan.perceus_calls.len() + plan.perceus_method_calls.len(),
            fallback_obj,
            fallback_spread,
        ));
    }

    PerceusFunctionReport {
        function_name: fn_label,
        filename,
        span: span_of(None),
        is_root,
        declared_ownership: plan.declared_ownership,
        granted_unique: plan.unit_perceus_unique,
        granted_tree_unique: plan.unit_perceus_unique && tree_p0,
        borrow_args: plan.unit_borrow_args,
        granted_tree_borrow: tree_b,
        packed_new: plan.packed_literals.len(),
        packed_reuse: plan.reuse_packed_schemas.len(),
        reuse_spread: plan.reuse_spreads.len() + planned_inner_spread_objs.len(),
        array_ops: total_array_ops,
        sroa_elided: plan.sroa_object_pcs.len(),
        escaped_reads: plan.escape_after_read_pcs.len(),
        subtree_object_escapes,
        fallback_obj,
        fallback_spread,
        issues,
    }
}
